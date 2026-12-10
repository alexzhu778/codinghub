#!/usr/bin/env node
// 会话新生（Rotate）核心手术脚本 —— 原壳换新原生 ID（阶段 021 · D-014 终稿）
//
// 用途：跨引擎「会话新生」：保留常驻 herdr 终端壳与全部 Ovis 布局/隔离环境，优雅停旧引擎进程 →
//       退回原壳常驻 shell → 剥离旧 --conversation/--resume 启动全新原生会话（隔离目录 instance_dir
//       绝不改名）→ 注入接棒首句 → 捕获新原生 ID 原子回写 roster 第 4 列 / run-session.sh / hc 标签 /
//       LATEST.md YAML 头。不用 /clear、不换壳、零业务仓污染。
//
// 用法：
//   node scripts/rotate.mjs <职位> --prepare  [--project-root <dir>]     # 挂 rotating（auto 模式），写锁+标签
//   node scripts/rotate.mjs <职位> --exec     [--inline] [--hard-fallback]  # 质检 .pending-handoff.md 后手术换新
//   node scripts/rotate.mjs <职位> --complete [--project-root <dir>]     # 新会话接棒确认：清标签/删锁/冲刷 .inbox/
//   node scripts/rotate.mjs <职位> --force    [--project-root <dir>]     # 强制重生：hc interrupt + 仅 1 次写作机会
//   node scripts/rotate.mjs <职位> --cancel   [--project-root <dir>]     # 取消新生：清标签/删锁/删草稿/冲刷 .inbox/
//   node scripts/rotate.mjs <职位> --adopt    [--project-root <dir>]     # 捕获失败后人工收尾（I-111；仅宿主机 human）
//   （--prepare/--exec/--force 可选指定目标：--engine <席位引擎，见 engines.json seat=true> --model <id> --effort <level>；
//     --prepare 写入 .rotate.lock 的 target 字段，--exec 自动读取（显式 CLI 参数优先）；换指定 Agent 重生时
//     忽略旧隔离壳、按目标引擎拉新并原子回写 roster 第 2/4 列、清除旧 agent_panel.* 隔离标签）
//   node scripts/rotate.mjs <职位> --search <关键词> [--limit N] [--json] [--project-root <dir>]  # 只读归档检索
//   （内部）--detached-worker：--exec 脱离进程组的后台手术进程；--inline：同步单测模式，不 detach。
//
// 退出码：0=成功 ｜ 2=用法错误 ｜ 3=未找到项目根/roster/职位 ｜ 4=权限拒绝（D-014 分级介入铁律）
//         5=状态冲突（已 rotating/无锁/锁不符）｜ 6=.pending-handoff.md 质检打回（绝不停旧进程）
//         7=手术执行失败（停旧/起新/回写失败；锁留 switching 交 watchdog 死锁检测接管）
//
// 权限矩阵（D-014，见 canIntervene）：--prepare/--exec/--complete 仅目标角色自身或宿主机 human；
//   --force/--cancel 在目标 rotating 时仅 human，rotating_blocked 时放宽 M 模式 leader（限下属
//   supervisor/verifier）；supervisor/verifier 永无权解除/强切任何席位。身份识别沿用仓内既有做法
//   （$HC_TERMINAL_ID + roster 映射 + /proc 祖先链反查），无任何可冒充 human 的后门；不在任何
//   已绑定 hc 终端内 ⇒ 一律宿主机 human（S/M 同权，覆盖宿主 SSH 与 :7320 面板触发路径；S 模式
//   agent 须在其自身 hc 终端内操作，终端内仍拒止 --force/--cancel）。
//
// 可注入测试开关（只削弱副作用，绝不放宽权限校验）：
//   HC_BIN=假 hc 脚本（经 hc.mjs 拦截全部 hc 调用；置位时 resetShellPty 默认路径零真实副作用——零 /proc 写、零 kill）；
//   CODINGHUB_ROTATE_SETTINGS_FILE=临时配置；
//   ROTATE_NOW_MS=时钟覆盖（死锁判定）；ROTATE_POLL_MS=轮询间隔（默认 400）；
//   ROTATE_STOP_TIMEOUT_MS=停旧超时（默认 20000）；ROTATE_ENGINE_WAIT_MS=等新进程前台超时（默认 25000）；
//   ROTATE_READY_SETTLE_MS=herdrNative status 就绪 settle 等待（默认 500）；
//   ROTATE_PTY_SETTLE_MS=PTY 复位 settle 等待（默认 pollMs≤50 时 0、运行态 120）；
//   ROTATE_NULL_STATUS_WAIT_MS=status 空值冷启动保护窗（默认 4000）；
//   ROTATE_NEWID_TIMEOUT_MS=捕获新原生 ID 超时（默认 120000）；ROTATE_FORCE_WAIT_MS=强制重生写作窗
//   覆盖（默认全局配置 prepareTimeoutMin*60000）；
//   ROTATE_FIRST_SENTENCE_WAIT_MS=接棒首句送达等待上限（默认 180000）；
//   ROTATE_ADOPT_WAIT_MS=--adopt 反查轮询超时（默认 10000，即契约至多 10 秒）。

import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, readlinkSync, readdirSync, readSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';
import { request as httpRequest } from 'node:http';
import { homedir as osHomedir, userInfo as osUserInfo } from 'node:os';
import { dirname, join, basename, isAbsolute, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, parseRoster, updateRosterMember, upsertRosterSeatEnv } from './roster.mjs';
import { findPersistedSeatEnv, probeLiveSeatEnv } from './seat-env.mjs';
import { hc, hcGet, resolveFromProcAncestry, stripAnsi } from './hc.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { assertWritableRoot, isTestMode } from './test-guard.mjs';
import { appendDisableNativeSubagentFlags, applyMailInjectToCommand, assembleMailChannelInject, buildModelEffortArgs, captureOmpConfigSnapshot, cleanupPiSessionArtifacts, expandTilde, extractIdFromArgv, extractScreenModelEffort, extractSessionRuntimeConfig, findPiMatchingSessionStems, getAllSessionFlags, getEngineSpec, getRotateSpec, getSessionArgSpec, hasEnabledSubcliForMember, isPidAlive, launchArgvTokens, listEngineSessionIds, loadEngines, lookupNativeIdByEngine, materializeMailInjectFiles, measureSessionStorage, nativeFileExists, nativeProcessAlive, normalizeModelCompareKey, paneEnvPrefix, paneFullAccessFlagsEnv, readProcEnvVar, resolveSessionTranscriptPath, restoreOmpConfigSnapshot, stripDisableNativeSubagentFlags, stripModelEffortArgs, validateEngineEffort, wrapPaneLaunchArgv, wrapPaneLaunchCommand } from './engines.mjs';
import { clearTerminalDraft, inspectPromptDraftFromScreen, parseTerminalStatusDecision, unwrapHcReadScreenText, readStashedDraft, clearStashedDraft, pasteTextNoEnter, PTY_SEND_TIMEOUT_MS, STASHED_DRAFT_FILENAME } from './pty-lock.mjs';
import { readRotateSettings } from './rotate-config.mjs';
import { appendMailLog, enqueueMail, kickMail, listQueue, migrateLegacyHandoffs, normalizeNativeId, readMail, resetSeatNotificationsOnSessionChange, transitionMail } from './mail.mjs';
import { buildCourierCtx, deliverSystemNow, safeGet } from './courier.mjs';
import { deliverWithUnifiedLock } from './mail/steps/dispatch.mjs';
import { readRegistry, registerProject } from './registry.mjs';
import { getInputSpec, locateInput } from './input/lib.mjs';

// ---------- 常量 ----------

/** 对外生命周期标签（hc label <term> codinghub.lifecycle=...；空值清除，两态对外极简统一）。 */
export const LIFECYCLE_LABEL = 'codinghub.lifecycle';
/** 锁文件名：置于 work/handoffs/<role>/ 内按角色物理隔离（D-014 内部细记 phase/mode/retryCount）。 */
export const ROTATE_LOCK_FILENAME = '.rotate.lock';
/** 老会话写作唯一触碰文件；质检吸收后由脚本删除。 */
export const PENDING_HANDOFF_FILENAME = '.pending-handoff.md';
/** LATEST.md 体积预算（AGENTS.md：总字节严格 ≤ 16 KiB；完整快照走 archive/，不静默丢内容）。 */
const LATEST_MAX_BYTES = 16 * 1024;
/** .pending-handoff.md 质检上限（契约：≤ 24 KiB）。 */
const PENDING_MAX_BYTES = 24 * 1024;
/** 清洗稿工具输出保留头部字符数（契约：剥离 > 800 字符的尾部）。 */
const TOOL_OUTPUT_MAX_CHARS = 800;
/** 清洗读入内存护栏：超限直接放弃清洗（10 MB 级 jsonl 常态，128 MB 是防 OOM 死线）。 */
const TRANSCRIPT_MAX_FILE_BYTES = 128 * 1024 * 1024;
/** I-090 手术日志 rotate.log 路径文件名（work/handoffs/<role>/rotate.log，含 --detached-worker 全程）。 */
const ROTATE_LOG_FILENAME = 'rotate.log';
/** C077 关闭提示建议（S1 结论）：claude 拉起一律前置 shell 赋值前缀（禁 env VAR=… 形式，herdr 会把 agent 识别成 env）+ 追加 --settings；隔离脚本路径只加赋值前缀（脚本/exec 行零触碰）。 */
export const CLAUDE_SUGGESTION_ENV_ASSIGN = 'CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false';
export const CLAUDE_SUGGESTION_SETTINGS_ARGS = `--settings '${JSON.stringify({ promptSuggestionEnabled: false })}'`;
/** A6 重生/复活邮寄 AGY 隔离变量全集（与 agy-shim.sh 副号形态一致）。
 * I-114/I-188：宿主形态还必须剥掉 ssh 登录/禁更新残留，避免桌面宿主 agy 误判无头会话而报 Please sign in。
 * C085：GNU env 的 `-u` 选项必须全部位于首个 NAME=VALUE 之前，否则 `-u` 会被当成要执行的命令（127）。 */
const AGY_HOST_ENV_PREFIX = 'env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus';
/** I-234：宿主原生目录已存在 0600 文件令牌时的启动前缀——不再剥 FORCE_FILE（显式置 1 走文件后端），
 * 其余剥离项与 AGY_HOST_ENV_PREFIX 一致（C085：所有 -u 位于首个 NAME=VALUE 之前；DBUS 保持通畅）。 */
export const AGY_HOST_FILE_TOKEN_ENV_PREFIX = 'env -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus';
const AGY_SUB_ENV_PREFIX = (agyHome) => `env HOME=${shellSingleQuote(agyHome)} AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=disabled: AGY_CLI_DISABLE_AUTO_UPDATE=true`;
/** I-234：宿主机原生目录 0600 文件令牌（agy 文件后端）相对宿主 HOME 的路径。 */
const AGY_HOST_FILE_TOKEN_REL = join('.gemini', 'antigravity-cli', 'antigravity-oauth-token');
/** I-090 rotate.log 截尾阈值：超过 262144 字节（256 KiB）原地保留尾部 131072 字节（128 KiB）。 */
const ROTATE_LOG_MAX_BYTES = 262_144;
/** I-090 rotate.log 截尾保留的尾部字节数。 */
const ROTATE_LOG_TAIL_BYTES = 131_072;
/** I-090：上一班自写主观热记忆的归档标记（assembleHandoffMarkdown 非硬兜底正文固定首行）。 */
const SUBJECTIVE_ARCHIVE_MARKER = '<!-- 以下为上一班会话自写的主观热记忆';

/**
 * D1（C154 二.2）统一写作指令构造（纯字符串函数，auto/force 两模式逐字对齐既有文案）：
 *  - mode 'auto' 与阶段 079 起 server.mjs 的 buildRotateShout 逐字完全一致；
 *  - mode 'force' 与 cmdForce 原 instruct 逐字完全一致（limitMinutes 由调用方按 forceWaitMs 取整；
 *    未传时按全局 prepareTimeoutMin 取整，下限 1 分钟）。
 * 绝不读屏、绝不触碰终端/邮局——只负责文案，投递与暂存归投递员。
 */
export function buildRotateWriteInstruction(role, { mode = 'auto', limitMinutes = null } = {}) {
  const lines = ['# 🔄 正在进行会话新生，请稍候约 1 分钟', ''];
  if (mode === 'force') {
    const numericLimit = limitMinutes === null || limitMinutes === undefined ? null : Number(limitMinutes);
    const limit = Number.isFinite(numericLimit)
      ? Math.round(numericLimit)
      : Math.max(1, Math.round((readRotateSettings().prepareTimeoutMin * 60_000) / 60_000));
    lines.push(`[强制重生] 你已被强制进入会话新生流程（限时 ${limit} 分钟，仅此一次写作机会）。请立即把交接写进 work/handoffs/${role}/${PENDING_HANDOFF_FILENAME}，核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏。写完即止，脚本会自动接手。`);
  } else {
    lines.push(`[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/${role}/.pending-handoff.md` +
      `（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），` +
      `写完执行 rotate.mjs ${role} --exec。`);
  }
  return lines.join('\n');
}

const NOW_MS = () => (process.env.ROTATE_NOW_MS ? Number(process.env.ROTATE_NOW_MS) : Date.now());
const POLL_MS = () => (Number(process.env.ROTATE_POLL_MS) || 400);
const sleep = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };

/** 邮局 system 信同步投递上限（cmdForce 写作指令 / 接棒首句）：生产 75s（与旧 hc send 上限同源），
 * HC_BIN 测试环境 1ms（deliverSystemNow 以 >0 为显式等待，0 会被当作 60s 默认；1ms 即零真实等待，
 * 信留局由投递员补投）；ROTATE_MAIL_AWAIT_MS 可显式覆盖。 */
const MAIL_AWAIT_MS = () => (process.env.ROTATE_MAIL_AWAIT_MS !== undefined
  ? Number(process.env.ROTATE_MAIL_AWAIT_MS)
  : (process.env.HC_BIN ? 1 : PTY_SEND_TIMEOUT_MS));
/** 接棒首句送达等待上限（D3 / C154 二.1）：缺省 180s；deps.firstSentenceWaitMs / 环境变量可覆盖。 */
const FIRST_SENTENCE_WAIT_DEFAULT_MS = 180_000;
function firstSentenceWaitMs(deps) {
  const fromDeps = Number(deps?.firstSentenceWaitMs);
  if (Number.isFinite(fromDeps) && fromDeps >= 0) return fromDeps;
  const fromEnv = Number(process.env.ROTATE_FIRST_SENTENCE_WAIT_MS);
  if (Number.isFinite(fromEnv) && fromEnv >= 0) return fromEnv;
  // HC_BIN 是测试隔离假 hc（无真实投递链）：保持旧单测/嵌入夹具零空等；需要实测等待的单测
  // 用 deps.firstSentenceWaitMs 显式覆盖。生产（HC_BIN 未置位）严格 180s。
  if (process.env.HC_BIN) return 0;
  return FIRST_SENTENCE_WAIT_DEFAULT_MS;
}
/** 接棒首句状态轮询间隔：deps.firstSentencePollMs 可覆盖，默认 200ms（100–250ms 区间）。 */
function firstSentencePollMs(deps) {
  const n = Number(deps?.firstSentencePollMs);
  return Number.isFinite(n) && n >= 0 ? n : 200;
}
const sleepAsync = (ms) => new Promise((resolve) => { setTimeout(resolve, Math.max(0, Number(ms) || 0)); });

/** 首句是否已送达：只认本次入队 id；去重命中的旧信必须用本次投递时刻复核，防同文重跑误判。 */
function isFirstSentenceDelivered(letter, firstSent, firstSentStartMs) {
  if (!letter) return false;
  if (letter.state === 'delivered') return true;
  const notifiedAt = Number(letter.notifiedAt) || 0;
  if (!(notifiedAt > 0)) return false;
  if (firstSent?.deduped && notifiedAt < firstSentStartMs) return false;
  return true;
}

/** 首句未送达/捕获超时的统一提示：两种失败都必须明确给出宿主机 human 的 --adopt 收尾命令。 */
function adoptHint(role) {
  return `可由宿主机 human 执行 rotate.mjs ${role} --adopt 收尾`;
}

/**
 * 等接棒首句送达（D3 / C154 二.1）：投递成功后最多等 waitMs；读到 delivered/notifiedAt 即返回；
 * dead 立即结束；超时返回 last holdReason/state/reason。返回 { ok, letter, detail }。
 */
async function waitFirstSentenceDelivered({ root, role, letterId, firstSent, firstSentStartMs, deps }) {
  const deadline = Date.now() + firstSentenceWaitMs(deps);
  const pollMs = firstSentencePollMs(deps);
  let letter = letterId ? readMail(root, role, letterId) : null;
  for (;;) {
    if (isFirstSentenceDelivered(letter, firstSent, firstSentStartMs)) return { ok: true, letter };
    if (letter?.state === 'dead') return { ok: false, letter, detail: letter.deadReason || 'dead' };
    const now = Date.now();
    if (now >= deadline) {
      return { ok: false, letter, detail: letter?.holdReason || letter?.state || firstSent?.reason || 'timeout' };
    }
    await sleepAsync(Math.min(pollMs, Math.max(1, deadline - now)));
    letter = letterId ? readMail(root, role, letterId) : null;
  }
}
/** 邮局 ctx 装配（clock 用真实时间，防测试冻结时钟下 deliverSystemNow 轮询死等）。 */
function buildRotateMailCtx(root, deps) {
  return buildCourierCtx({
    root,
    hc: deps.hc,
    ...(typeof deps?.paste === 'function' ? { paste: deps.paste } : {}),
    ...(deps?.gate ? { gate: deps.gate } : {}),
    now: () => Date.now(),
    sleep: async (ms) => sleep(Number(ms)),
  });
}

/** 本机内部投递接口 URL：显式 CODINGHUB_MAIL_INTERNAL_URL 优先，否则当前服务端口。 */
export function resolveMailInternalUrl(env = process.env) {
  const explicit = String(env.CODINGHUB_MAIL_INTERNAL_URL || '').trim();
  if (explicit) return explicit;
  return `http://127.0.0.1:${Number(env.INITIALIZER_PORT || env.PORTAL_PORT || 7320)}`;
}

/** 客户端 socket 超时 = min(90000, max(15000, awaitMs + 15000))。 */
export function mailInternalClientTimeoutMs(awaitMs) {
  const n = Number(awaitMs);
  return Math.min(90_000, Math.max(15_000, (Number.isFinite(n) ? n : 0) + 15_000));
}

/** 单次 node:http POST（agent:false + Connection: close）；只回报连接是否建立与 HTTP 结果，绝不本地重投。 */
function postInternalMailSystemNow(body, { timeoutMs } = {}) {
  return new Promise((resolve) => {
    let url;
    try { url = new URL(resolveMailInternalUrl()); } catch { resolve({ connected: false, error: 'bad_url' }); return; }
    if (url.protocol !== 'http:') { resolve({ connected: false, error: 'bad_url' }); return; }
    const payload = JSON.stringify(body);
    let connected = false;
    let settled = false;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      resolve(result);
    };
    const req = httpRequest({
      hostname: url.hostname,
      port: url.port || 80,
      path: `${url.pathname.replace(/\/$/, '')}/_internal/mail/system-now`,
      method: 'POST',
      agent: false,
      headers: {
        'Content-Type': 'application/json',
        'Content-Length': Buffer.byteLength(payload),
        Connection: 'close',
      },
    }, (res) => {
      let text = '';
      res.setEncoding('utf8');
      res.on('data', (c) => { if (text.length < 64 * 1024) text += c; });
      res.on('end', () => {
        let parsed = null;
        try { parsed = JSON.parse(text || '{}'); } catch { /* 非 JSON 响应按空 */ }
        finish({ connected, status: res.statusCode, body: parsed });
      });
      res.on('error', (e) => finish({ connected, error: String(e?.code || e?.message || e) }));
    });
    req.on('socket', (socket) => {
      if (!socket.connecting) { connected = true; return; }
      socket.once('connect', () => { connected = true; });
    });
    req.on('error', (e) => finish({ connected, error: String(e?.code || e?.message || e) }));
    req.setTimeout(timeoutMs, () => {
      const err = new Error('timeout');
      err.code = 'ETIMEDOUT';
      req.destroy(err);
    });
    req.end(payload);
  });
}

/**
 * rotate 同步 system 信投递（080 S1）：先 enqueueMail 0 秒落盘拿 id，再 node:http 按 id 请求本机
 * /_internal/mail/system-now。仅「连接从未建立 + ECONNREFUSED/EHOSTUNREACH/ENETUNREACH」记一行
 * offline_fallback 后进程内投递同一 ID；其余 HTTP 结果（404/409/5xx/已连接后 reset/timeout）一律不本地重投，
 * 返回 id + 当前信状态（信已在 queue，由服务端常驻投递员补投）。HC_BIN 且无显式 URL（测试隔离）直接走旧本地路径。
 */
export async function deliverSystemNowPreferServer(root, role, signedText, {
  awaitMs = 60_000,
  from = 'rotate',
  type = null,
  engine = null,
  term = null,
  sessionScoped = false,
  boundNativeId = null,
  urgent = false,
  deps = null,
  ctx: injectedCtx = null,
} = {}) {
  if (!root || !role || typeof signedText !== 'string' || !signedText.trim()) return { ok: false, error: 'bad_args' };
  const ctx = injectedCtx ?? buildRotateMailCtx(root, deps ?? {});
  // 080 F1（C097）：落盘前先解析目标窗格地址并写进信封；解析不到就拒绝落盘，
  // 绝不把同步信留给 tick 投到 roster 默认窗格（跨引擎接棒首句也不得早于目标确定）。
  let targetTerm = null;
  if (term) {
    const g = safeGet(ctx, term);
    if (!g || g.error) return { ok: false, error: 'target_unresolved', code: 'target_unresolved', term: String(term) };
    targetTerm = String(g.address || g.name || term);
  }
  const targetEngine = engine ? String(engine) : null;
  let id;
  let enqueuedDeduped = false;
  try {
    const enq = enqueueMail(root, { from, to: role, type, system: true, signed: signedText, targetTerm, targetEngine, sessionScoped, boundNativeId, urgent });
    id = enq.id;
    enqueuedDeduped = Boolean(enq.deduped);
  } catch (e) {
    return { ok: false, error: String(e?.message ?? e) };
  }
  const localDeliver = (reason) => {
    if (reason) {
      try { appendMailLog(root, role, 'offline_fallback', { from, to: role, id, reason }); } catch { /* 日志失败不阻塞 */ }
    }
    return deliverSystemNow(ctx, role, signedText, { awaitMs, from, type, engine, term: targetTerm || term, enqueuedId: id, sessionScoped, boundNativeId, urgent })
      .then((res) => ({ ...res, deduped: enqueuedDeduped || Boolean(res?.deduped) }));
  };
  const explicitUrl = String(process.env.CODINGHUB_MAIL_INTERNAL_URL || '').trim();
  if (process.env.HC_BIN && !explicitUrl) return localDeliver(null); // 测试隔离：零网络，保持旧路径
  const awaitMsNum = Number.isFinite(Number(awaitMs)) ? Number(awaitMs) : 60_000;
  const body = { root, role, id, awaitMs: awaitMsNum };
  if (targetEngine) body.engine = targetEngine;
  if (targetTerm) body.term = targetTerm; // 只触发已落盘目标；服务端校验冲突不改道
  const r = await postInternalMailSystemNow(body, { timeoutMs: mailInternalClientTimeoutMs(awaitMsNum) });
  if (r.connected) {
    const reply = r.body && typeof r.body === 'object' ? r.body : {};
    if (r.status >= 200 && r.status < 300) return { ...reply, id: reply.id ?? id, deduped: enqueuedDeduped || Boolean(reply.deduped) };
    const rec = readMail(root, role, id);
    return {
      ok: false,
      id,
      deduped: enqueuedDeduped,
      transport: 'http',
      status: r.status ?? null,
      code: reply.code ?? 'http_error',
      state: rec?.state ?? null,
      hold: rec?.holdReason ?? null,
      via: rec?.via ?? null,
    };
  }
  const code = String(r.error || 'connect_error').toLowerCase();
  if (['econnrefused', 'ehostunreach', 'enetunreach'].includes(code)) return localDeliver(code);
  const rec = readMail(root, role, id);
  return {
    ok: false,
    id,
    deduped: enqueuedDeduped,
    transport: 'error',
    code,
    state: rec?.state ?? null,
    hold: rec?.holdReason ?? null,
    via: rec?.via ?? null,
  };
}

/** 宿主 HOME（os.userInfo().homedir；无 passwd 条目回退 os.homedir）。 */
function hostHomedir() {
  try { return osUserInfo().homedir || osHomedir(); } catch { return osHomedir(); }
}

/**
 * I-216：非隔离启动命令的「宿主 HOME」基准——优先 $HOME（命令最终在目标常驻 shell 的 HOME 下执行，
 * 与 scripts/agy-shim.sh 的 `${AGENT_PANEL_DATA_DIR:-$HOME/.agent-panel}` 语义一致），缺省回退 os 宿主 HOME。
 * 单测钉死 HOME 即可得到确定性结果，不依赖运行机的真实家目录。
 */
function effectiveHostHome(hostHome = null) {
  if (hostHome) return hostHome;
  const envHome = String(process.env.HOME || '').trim();
  return envHome || hostHomedir();
}

/**
 * I-234：宿主原生 agy 是否已有 0600 文件令牌（`<host>/.gemini/antigravity-cli/antigravity-oauth-token`）。
 * 存在即应走文件后端（保留 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1），不得再按钥匙串形态剥掉该变量。
 * hostHome 缺省取 effectiveHostHome()（$HOME 优先，测试钉死 HOME 即确定性）；任何异常容错返回 false。
 */
export function hasHostAgyFileToken(hostHome = null) {
  try {
    const host = effectiveHostHome(hostHome);
    return Boolean(host) && existsSync(join(host, AGY_HOST_FILE_TOKEN_REL));
  } catch {
    return false;
  }
}

/** I-216：agent-panel「设为默认」原子写的 agy 默认账号指针文件名（<data-dir>/antigravity-default-home）。 */
export const AGY_DEFAULT_HOME_POINTER = 'antigravity-default-home';
/** 走零拷贝 shim 的 CLI（install.sh 在 $DEPLOY_ROOT/shims 下铺设同名软链）。engine-specific: 静态门禁豁免——shim 协议资产，不参与「可选 / 允许」判定。 */
const ZERO_COPY_SHIM_ENGINES = Object.freeze(new Set(['claude', 'codex', 'kimi', 'grok']));

/**
 * I-216：读 agy 默认账号指针（只读文件，无副作用）——`<dataDir>/antigravity-default-home` 首行 trim 后
 * 必须是**存在的目录**才有效。dataDir 优先级：显式参数 → $AGENT_PANEL_DATA_DIR → <hostHome>/.agent-panel
 * （与 scripts/agy-shim.sh 的指针位一致；hostHome 缺省取 $HOME，再回退 os 宿主 HOME）。返回目录路径或 null。
 */
export function readAgyDefaultHome({ dataDir = null, hostHome = null } = {}) {
  const home = effectiveHostHome(hostHome);
  const dir = dataDir || process.env.AGENT_PANEL_DATA_DIR || join(home, '.agent-panel');
  let first = '';
  try {
    first = String(readFileSync(join(dir, AGY_DEFAULT_HOME_POINTER), 'utf8')).split('\n')[0].trim();
  } catch {
    return null;
  }
  if (!first || !isAbsolute(first)) return null;
  try { return statSync(first).isDirectory() ? first : null; } catch { return null; }
}

/** 两个目录是否同一实体（realpath 两侧比较；软链宿主目录兼容；失败回退字面相等）。 */
function sameHomeDir(a, b) {
  if (!a || !b) return false;
  const real = (p) => { try { return realpathSync(p); } catch { return String(p); } };
  return a === b || real(a) === real(b) || a === real(b) || real(a) === b;
}

/**
 * I-216：定位 install.sh 部署的零拷贝 shim 目录（$DEPLOY_ROOT/shims）：
 * 显式 env 覆盖 → 本脚本所属部署根（<scripts 的上级>/shims，部署与 --in-place 都命中）→
 * $CODINGHUB_PREFIX/share/codinghub/shims → $HOME/.local/share/codinghub/shims。
 * 是否真实存在由调用方判定（prependShimsPath 的默认路径）。
 */
export function resolveDeployShimsDir({ hostHome = null, env = process.env, selfPath = null } = {}) {
  const explicit = String(env.CODINGHUB_DEPLOY_SHIMS_DIR || '').trim();
  if (explicit) return explicit;
  let self = selfPath;
  if (!self) { try { self = fileURLToPath(import.meta.url); } catch { self = ''; } }
  if (self) {
    const besideScripts = join(dirname(dirname(self)), 'shims');
    if (existsSync(besideScripts)) return besideScripts;
  }
  const prefix = String(env.CODINGHUB_PREFIX || '').trim();
  if (prefix) return join(prefix, 'share', 'codinghub', 'shims');
  const home = hostHome || String(env.HOME || '').trim() || hostHomedir();
  return join(home, '.local', 'share', 'codinghub', 'shims');
}

/**
 * I-216：把 shims 目录前置到 PATH 首位（只作用于本条启动命令，不改常驻 shell）：
 * `PATH='<shims>':$PATH <cmd>`。shimsDir 显式注入时按注入值使用（测试用）；缺省解析部署根且目录必须存在，
 * 不存在则原样返回。非零拷贝引擎/无 shim 目录时零变化。
 */
export function prependShimsPath(cmd, { shimsDir = null, hostHome = null, env = process.env } = {}) {
  let dir = '';
  if (shimsDir !== null && shimsDir !== undefined) {
    dir = String(shimsDir).trim();
  } else {
    const cand = resolveDeployShimsDir({ hostHome, env });
    try { dir = existsSync(cand) && statSync(cand).isDirectory() ? cand : ''; } catch { dir = ''; }
  }
  if (!dir) return cmd;
  return `PATH=${shellSingleQuote(dir)}:$PATH ${cmd}`;
}

/**
 * I-216：宿主非隔离启动的鉴权环境修正（彻底不依赖旧壳 PATH 顺序）：
 *  - agy：优先读默认账号指针，指向存在的副号目录 → rebuildAgyLaunchCommand 显式 HOME/文件 token
 *    （不赌 shell 里 agy 解析到哪个二进制）；指针缺失/指向宿主 → 宿主已有文件令牌时按文件后端前缀拉起，
 *    否则 shims 目录存在时 PATH 置顶走 shim（I-234：连绝对路径 $HOME/.local/bin/agy 也覆盖）。
 *  - claude/codex/kimi/grok：shims 目录存在时 PATH 置顶，保证新壳即便把 ~/.local/bin 排在前面也先命中 shim。
 *  - 其他引擎（pi 等）零变化。agyDefaultHome 显式传入（含 null）时不再读指针文件（测试注入）。
 */
export function applyHostAccountEnvironment(cmd, engine, { hostHome = null, shimsDir = null, agyDefaultHome, env = process.env } = {}) {
  if (engine === 'agy') {
    const host = effectiveHostHome(hostHome);
    const pointer = agyDefaultHome !== undefined ? agyDefaultHome : readAgyDefaultHome({ hostHome: host });
    if (pointer && !sameHomeDir(pointer, host)) {
      const rebuilt = rebuildAgyLaunchCommand(cmd, pointer, host);
      if (rebuilt !== cmd) return rebuilt;
    }
    // I-234：宿主原生目录已有文件令牌 → 无论命令是 shim 名还是绝对路径，都显式走文件后端前缀。
    if (hasHostAgyFileToken(host)) return rebuildAgyLaunchCommand(cmd, host, host);
    return prependShimsPath(cmd, { shimsDir, hostHome: host, env });
  }
  if (ZERO_COPY_SHIM_ENGINES.has(engine)) return prependShimsPath(cmd, { shimsDir, hostHome, env });
  return cmd;
}

/**
 * C077：claude 拉起命令关闭提示建议——直接命令/复活命令：shell 赋值前缀 + `--settings '{"promptSuggestionEnabled":false}'`。
 * cmd 不得已带同款前缀（幂等调用仅由调用方保证）；settings 词符经 shellSingleQuote 由拼接处统一引用，此处原样拼接。
 */
export function wrapClaudeNoSuggestionCommand(cmd) {
  return `${CLAUDE_SUGGESTION_ENV_ASSIGN} ${cmd} ${CLAUDE_SUGGESTION_SETTINGS_ARGS}`;
}

/** C077 隔离脚本路径：只在 `bash '<run-session.sh>'` 调用前加赋值前缀（脚本文件与 exec 行零触碰）。 */
export function prefixClaudeNoSuggestionCommand(cmd) {
  return `${CLAUDE_SUGGESTION_ENV_ASSIGN} ${cmd}`;
}

/**
 * A6（I-114）：agy 复活/同引擎新生无实例脚本时按 codinghub.agy_home 标签重建启动命令——
 * 标签为宿主 HOME 且宿主已有 0600 文件令牌 → AGY_HOST_FILE_TOKEN_ENV_PREFIX（文件后端，保留 FORCE_FILE=1）；
 * 标签为宿主 HOME 且无文件令牌 → `env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus …`；
 * 其他 HOME → `env HOME=<标签> AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=disabled: AGY_CLI_DISABLE_AUTO_UPDATE=true …`；
 * 无标签 → 原样返回（跟随默认）。宿主比较取两侧 realpath（软链宿主目录兼容），失败回退字面相等。
 * hostHome：可选宿主 HOME 注入（测试用）；缺省仍调用 hostHomedir()，旧调用方零改动。
 */
export function rebuildAgyLaunchCommand(cmd, agyHome, hostHome = null) {
  if (!agyHome || typeof agyHome !== 'string' || !agyHome.trim()) return cmd;
  const label = agyHome.trim();
  const host = hostHome ?? hostHomedir();
  const real = (p) => { try { return realpathSync(p); } catch { return p; } };
  const isHost = label === host || label === real(host) || real(label) === real(host);
  if (!isHost) return `${AGY_SUB_ENV_PREFIX(label)} ${cmd}`;
  return hasHostAgyFileToken(host) ? `${AGY_HOST_FILE_TOKEN_ENV_PREFIX} ${cmd}` : `${AGY_HOST_ENV_PREFIX} ${cmd}`;
}

/**
 * A6：跨引擎新生到非 agy 引擎——启动命令前置 `env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE -u AGY_SHIM_BYPASS
 * -u AGY_CLI_DISABLE_AUTO_UPDATE HOME=<宿主 HOME> DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus`（只作用于启动进程，
 * 不改常驻 shell；C085：`-u` 选项全部位于首个 NAME=VALUE 之前）；目标为 claude 时在 env 赋值列内合并
 * 建议关闭变量（C077：赋值语义，非 env 新命令）。hostHome：可选宿主 HOME 注入（测试用）；
 * 缺省仍调用 hostHomedir()，旧调用方零改动。
 */
export function crossEngineLaunchPrefix(targetEngine, hostHome = null) {
  const parts = ['-u AGY_CLI_FORCE_FILE_TOKEN_STORAGE', '-u AGY_SHIM_BYPASS', '-u AGY_CLI_DISABLE_AUTO_UPDATE', `HOME=${shellSingleQuote(hostHome ?? hostHomedir())}`, 'DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus'];
  if (targetEngine === 'claude') parts.push(CLAUDE_SUGGESTION_ENV_ASSIGN);
  return `env ${parts.join(' ')}`;
}

/** 默认 Unix 信号实现（buildDefaultDeps 与 resetShellPty 共用同一引用，供 resetShellPty 区分「注入实现」与「默认实现」）。 */
function defaultSignalPid(pid, sig) {
  try { process.kill(Number(pid), sig); return true; } catch { return false; }
}

// ---------- 路径与锁文件 ----------

/** work/handoffs/<role>/：会话新生交接区（S=agent ｜ M=leader/supervisor/verifier）。role 仅允许安全 token，防路径穿越。 */
export function getHandoffDir(root, role) {
  if (!/^[A-Za-z][A-Za-z0-9_-]{0,63}$/.test(String(role ?? ''))) throw new Error(`非法角色名: ${role}`);
  return join(root, 'work', 'handoffs', role);
}

/** 过程暂存 .pending-handoff.md 绝对路径。 */
export function pendingHandoffPath(root, role) {
  return join(getHandoffDir(root, role), PENDING_HANDOFF_FILENAME);
}

function ensureHandoffDirs(root, role) {
  assertWritableRoot(root, 'rotate.handoffDirs');
  const dir = getHandoffDir(root, role);
  mkdirSync(join(dir, 'archive'), { recursive: true });
  mkdirSync(join(dir, '.inbox'), { recursive: true });
  return dir;
}

/**
 * I-090 手术日志落盘：追加一行到 work/handoffs/<role>/rotate.log（含 --detached-worker 后台手术全程——
 * stdio:'ignore' 零控制台留痕病灶的唯一账本）。超过 ROTATE_LOG_MAX_BYTES（256 KiB）原地保留尾部
 * ROTATE_LOG_TAIL_BYTES（128 KiB）；任何异常静默吞掉绝不阻塞主流程。返回是否写入成功。
 */
export function appendRotateLog(root, role, tag, detail) {
  try {
    const dir = getHandoffDir(root, role);
    mkdirSync(dir, { recursive: true });
    const file = join(dir, ROTATE_LOG_FILENAME);
    try {
      const st = statSync(file);
      if (st.size > ROTATE_LOG_MAX_BYTES) {
        const buf = Buffer.allocUnsafe(ROTATE_LOG_TAIL_BYTES);
        const fd = openSync(file, 'r');
        try { readSync(fd, buf, 0, ROTATE_LOG_TAIL_BYTES, st.size - ROTATE_LOG_TAIL_BYTES); } finally { closeSync(fd); }
        writeFileSync(file, buf);
      }
    } catch { /* 首写无文件或读取失败：直接追加 */ }
    appendFileSync(file, `${new Date().toISOString()} [${role}] ${tag}: ${String(detail ?? '')}\n`);
    return true;
  } catch {
    return false;
  }
}

function atomicWriteText(file, text) {
  assertWritableRoot(file, 'rotate.atomicWrite');
  mkdirSync(dirname(file), { recursive: true });
  const tmp = `${file}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  writeFileSync(tmp, text, 'utf8');
  renameSync(tmp, file);
}

/**
 * 读锁：work/handoffs/<role>/.rotate.lock。字段模式（D-014 内部细记）：
 *   { pid, startedAt, phaseStartedAt, mode: 'auto'|'force', phase: 'preparing'|'switching'|'awaiting_new',
 *     retryCount, oldNativeId, hcTerm, engine, blocked?: true }（blocked 由 watchdog 置位，S3）。
 * 损坏/缺核心字段一律返回 null（坏锁不误判状态）。
 */
export function readRotateLock(root, role) {
  const file = join(getHandoffDir(root, role), ROTATE_LOCK_FILENAME);
  let raw;
  try { raw = readFileSync(file, 'utf8'); } catch { return null; }
  try {
    const j = JSON.parse(raw);
    if (!j || typeof j !== 'object' || Array.isArray(j)) return null;
    if (!Number.isInteger(j.pid) || typeof j.phase !== 'string') return null;
    return j;
  } catch {
    return null;
  }
}

/** 原子写锁：patch 合并既有锁（watchdog 递增 retryCount / 切 phase 复用）；无既有锁时 patch 为全量。 */
export function writeRotateLock(root, role, patch) {
  assertWritableRoot(root, 'rotate.writeLock');
  const next = { ...(readRotateLock(root, role) || {}), ...patch };
  atomicWriteText(join(getHandoffDir(root, role), ROTATE_LOCK_FILENAME), `${JSON.stringify(next, null, 2)}\n`);
  return next;
}

function deleteRotateLock(root, role) {
  assertWritableRoot(root, 'rotate.deleteLock');
  try { unlinkSync(join(getHandoffDir(root, role), ROTATE_LOCK_FILENAME)); } catch { /* 已不存在 */ }
}

// ---------- 生命周期标签 ----------

/** hc label 写/清 lifecycle（空值清除语义与 agent-panel set_labels 空串剥离一致）。 */
export function setHcLifecycle(term, value) {
  return hc(['label', term, value ? `${LIFECYCLE_LABEL}=${value}` : `${LIFECYCLE_LABEL}=`], 15_000);
}

/**
 * 新生状态判定（对外两态真源 = hc 标签；内部锁只做细化）：
 *   - 标签 rotating_blocked → 'rotating_blocked'；标签缺失 → null（遗留锁不算数，正常态）；
 *   - 标签 rotating + 锁 blocked:true → 'rotating_blocked'（watchdog 已判阻塞、标签尚在切换途中的竞态窗口）；
 *   - 标签 rotating + 死锁检测：phase ∈ {switching, awaiting_new} 且 NOW-phaseStartedAt ≥
 *     switchDeadlockMin（全局配置）且持锁 pid 已死 → 'rotating_blocked'（S3 watchdog 据此切标签告警；
 *     preparing 超时不在此判——那是 retryCount 同壳重试领域，归 watchdog）。
 * opts: { now, procRoot, settings, isPidAlive, lockReader } 供单测注入。
 */
export function isRoleRotating(root, role, termLabels, opts = {}) {
  const life = termLabels?.[LIFECYCLE_LABEL] ?? null;
  if (life === 'rotating_blocked') return 'rotating_blocked';
  if (life !== 'rotating') return null;
  const lock = opts.lockReader ? opts.lockReader(root, role) : readRotateLock(root, role);
  if (lock?.blocked === true) return 'rotating_blocked';
  if (lock && (lock.phase === 'switching' || lock.phase === 'awaiting_new')) {
    const settings = opts.settings ?? readRotateSettings();
    const now = Number(opts.now ?? NOW_MS());
    const alive = opts.isPidAlive ? opts.isPidAlive(lock.pid, opts.procRoot) : isPidAlive(lock.pid, opts.procRoot ?? '/proc');
    const started = Number(lock.phaseStartedAt ?? lock.startedAt ?? 0);
    if (Number.isFinite(started) && now - started >= settings.switchDeadlockMin * 60_000 && !alive) {
      return 'rotating_blocked';
    }
  }
  return 'rotating';
}

// ---------- .pending-handoff.md 机械质检 ----------

// 核心主题段判定：正则按宽松别名匹配（模型手写标题措辞不定）。breakpoint 为必选核心段，
// 其余四段（口头偏好/已改与验证/死胡同与被否/硬护栏）至少再命中 2 段（合计 ≥ 3 段）。
const PENDING_SECTIONS = Object.freeze([
  { key: 'breakpoint', required: true, re: /目标|断点|接下来|下一步|任务|continuation|next steps/i },
  { key: 'preferences', re: /偏好|约定|习惯|preference/i },
  { key: 'changes', re: /已改|改动|修改|变更|已验证|验证现状|changed|verified/i },
  { key: 'deadends', re: /死胡同|被否|走不通|不可行|放弃|dead.?end|rejected/i },
  { key: 'guardrails', re: /护栏|红线|严禁|务必|注意|guardrail|hard.?rules/i },
]);

/**
 * 机械质检（非空、≤ 24 KiB、必选核心段 + ≥3 主题段命中）。
 * 返回 { ok: true, sizeBytes, hits } 或 { ok: false, sizeBytes, reasons: [...] }。
 */
export function validatePendingHandoff(text, opts = {}) {
  const maxBytes = opts.maxBytes ?? PENDING_MAX_BYTES;
  const sizeBytes = Buffer.byteLength(String(text ?? ''), 'utf8');
  const trimmed = String(text ?? '').trim();
  if (!trimmed) return { ok: false, sizeBytes, reasons: ['文件为空'] };
  if (sizeBytes > maxBytes) return { ok: false, sizeBytes, reasons: [`体积 ${sizeBytes} 字节超上限 ${maxBytes}`] };
  const hits = [];
  const missing = [];
  for (const sec of PENDING_SECTIONS) {
    (sec.re.test(trimmed) ? hits : missing).push(sec.key);
  }
  if (!hits.includes('breakpoint')) {
    return { ok: false, sizeBytes, hits, reasons: [`缺核心主题段落（${hits.length}/5）`, '缺少必选「目标与精确断点」段'] };
  }
  if (hits.length < 3) {
    return { ok: false, sizeBytes, hits, reasons: [`核心主题段落不足（${hits.length}/5，需 ≥3）`, `未命中: ${missing.join('、')}`] };
  }
  return { ok: true, sizeBytes, hits };
}

// ---------- JSONL 清洗（archive/<ts>-<old_id8>-transcript.md） ----------

const utf8Len = (s) => Buffer.byteLength(s, 'utf8');

/** 工具输出截尾：> 800 字符保留头部并标注剥离量（纯人机对话文本永不截断）。 */
function truncateToolOutput(text, max = TOOL_OUTPUT_MAX_CHARS) {
  const s = String(text ?? '');
  if (s.length <= max) return s;
  return `${s.slice(0, max)}\n…[工具输出已剥离 ${s.length - max} 字符]`;
}

function contentItemText(item) {
  if (item === null || item === undefined) return null;
  if (typeof item === 'string') return item;
  if (typeof item !== 'object') return null;
  if (typeof item.text === 'string') return item.text;
  if (typeof item.content === 'string') return item.content;
  return null;
}

/**
 * 单行清洗：返回 { kind: 'text'|'tool'|null, role, text }。兼容四引擎行形：
 *   claude {type:user|assistant, message:{role, content:str|[]}} ／ codex {type:response_item, payload:{...}} ／
 *   agy {type:USER_INPUT|PLANNER_RESPONSE|GENERIC|SYSTEM_MESSAGE, status, content, tool_calls} ／ pi 与通用
 *   {message:{role, content}}。未知行形一律跳过（宁缺勿噪）。
 */
function cleanLine(obj) {
  if (!obj || typeof obj !== 'object') return null;
  const isToolItem = (it) => it && typeof it === 'object' && /^(tool_use|toolCall|function_call|tool_result|toolResult|function_call_output|tool)$/.test(String(it.type ?? it.role ?? ''));
  // —— agy transcript_full.jsonl（只读，零碰 .db）：仅收 status=DONE 的可见步骤
  if (typeof obj.type === 'string' && /^(USER_INPUT|PLANNER_RESPONSE|GENERIC|SYSTEM_MESSAGE)$/.test(obj.type)) {
    if (obj.status && obj.status !== 'DONE') return null;
    const content = typeof obj.content === 'string' ? obj.content : '';
    if (obj.type === 'USER_INPUT') return { kind: 'text', role: 'user', text: stripAgyEnvelope(content) };
    if (obj.type === 'SYSTEM_MESSAGE') return null;
    if (obj.type === 'GENERIC') return content ? { kind: 'tool', role: 'tool', text: content } : null;
    const text = content ? { kind: 'text', role: 'assistant', text: content } : null;
    const calls = Array.isArray(obj.tool_calls) ? obj.tool_calls : [];
    if (!text && calls.length === 0) return null;
    if (calls.length) {
      const names = calls.map((c) => c?.name).filter(Boolean).join('、');
      return text ?? { kind: 'tool', role: 'tool', text: `[工具调用] ${names}` };
    }
    return text;
  }
  // —— codex rollout
  if (obj.type === 'response_item' && obj.payload && typeof obj.payload === 'object') {
    const p = obj.payload;
    if (p.type === 'message') {
      const arr = Array.isArray(p.content) ? p.content : [];
      const text = arr.map(contentItemText).filter(Boolean).join('\n');
      return text ? { kind: 'text', role: p.role === 'assistant' ? 'assistant' : 'user', text } : null;
    }
    if (p.type === 'function_call') return { kind: 'tool', role: 'tool', text: `[工具调用] ${p.name ?? '?'} ${String(p.arguments ?? '')}` };
    if (p.type === 'function_call_output') return { kind: 'tool', role: 'tool', text: String(p.output ?? '') };
    return null;
  }
  // —— kimi wire.jsonl：context.append_message 携 { role, content, toolCalls } 信封（用户与助手消息）
  if (obj.type === 'context.append_message' && obj.message && typeof obj.message === 'object') {
    const msg = obj.message;
    const role = msg.role === 'assistant' ? 'assistant' : msg.role === 'tool' ? 'tool' : 'user';
    const prose = [];
    const tools = [];
    if (typeof msg.content === 'string') {
      if (msg.content) prose.push(msg.content);
    } else if (Array.isArray(msg.content)) {
      for (const it of msg.content) {
        if (!it || typeof it !== 'object') continue;
        if (it.type === 'thinking' || it.type === 'reasoning') continue; // 内部思考不上稿
        const t = contentItemText(it);
        if (t) prose.push(t);
      }
    }
    if (Array.isArray(msg.toolCalls)) {
      const names = msg.toolCalls.map((c) => c && typeof c === 'object' ? (c.name ?? c.toolName) : null).filter(Boolean);
      if (names.length) tools.push(`[工具调用] ${names.join('、')}`);
    }
    if (prose.length) return { kind: 'text', role, text: prose.join('\n') };
    if (tools.length) return { kind: 'tool', role: 'tool', text: tools.join('\n') };
    return null;
  }
  // —— claude / pi / 通用 message 信封
  const msg = obj.message && typeof obj.message === 'object' ? obj.message : (typeof obj.role === 'string' ? obj : null);
  if (!msg || typeof msg.role !== 'string') return null;
  const role = msg.role === 'assistant' ? 'assistant' : msg.role === 'tool' ? 'tool' : 'user';
  const content = msg.content;
  if (typeof content === 'string') return content ? { kind: role === 'tool' ? 'tool' : 'text', role, text: content } : null;
  if (!Array.isArray(content)) return null;
  const prose = [];
  const tools = [];
  for (const it of content) {
    if (!it || typeof it !== 'object') continue;
    if (it.type === 'thinking' || it.type === 'reasoning') continue; // 内部思考不上稿
    if (isToolItem(it)) {
      const t = contentItemText(it);
      const label = it.type === 'tool_use' || it.type === 'toolCall' || it.type === 'function_call' ? `[工具调用] ${it.name ?? ''} ${JSON.stringify(it.input ?? it.arguments ?? '')}` : (t ?? '');
      tools.push(label);
    } else {
      const t = contentItemText(it);
      if (t) prose.push(t);
    }
  }
  if (prose.length) return { kind: 'text', role, text: prose.join('\n') };
  if (tools.length) return { kind: 'tool', role: 'tool', text: tools.join('\n') };
  return null;
}

/** agy USER_INPUT 的 <USER_REQUEST> 信封剥离（对齐 ovis agy.ts agyUserText）。 */
function stripAgyEnvelope(text) {
  if (!text.startsWith('<USER_REQUEST>')) return text;
  const end = text.lastIndexOf('</USER_REQUEST>');
  return end > 0 ? text.slice('<USER_REQUEST>'.length, end).replace(/^\n|\n$/g, '') : text;
}

/**
 * 清洗旧 JSONL → 纯人机对话可读 markdown（工具输出截尾，其余原样）。只读源文件，零副作用。
 * 返回 markdown 字符串；文件缺失/超大/无可用行返回 null（优雅降级：跳过清洗稿继续轮换）。
 */
export function cleanTranscriptToMarkdown(engine, jsonlPath, opts = {}) {
  if (!jsonlPath || !existsSync(jsonlPath)) return null;
  let size = 0;
  try { size = statSync(jsonlPath).size; } catch { return null; }
  if (size > (opts.maxFileBytes ?? TRANSCRIPT_MAX_FILE_BYTES)) return null;
  let raw;
  try { raw = readFileSync(jsonlPath, 'utf8'); } catch { return null; }
  const header = [
    `# 对话清洗稿 · ${engine} · ${basename(jsonlPath)}`,
    '',
    `- 清洗自：\`${jsonlPath}\``,
    `- 规则：巨型工具输出（> ${TOOL_OUTPUT_MAX_CHARS} 字符）仅保留头部并标注剥离量；人机对话原话不删改。开局绝不整篇加载，按需 \`grep\` 追溯。`,
    '',
    '---',
    '',
  ].join('\n');
  const out = [];
  let tools = 0;
  let turns = 0;
  for (const line of raw.split('\n')) {
    const t = line.trim();
    if (!t) continue;
    let obj;
    try { obj = JSON.parse(t); } catch { continue; }
    const piece = cleanLine(obj);
    if (!piece) continue;
    const body = piece.kind === 'tool' ? truncateToolOutput(piece.text) : piece.text;
    if (piece.kind === 'tool') tools++;
    else turns++;
    const who = piece.kind === 'tool' ? 'tool' : piece.role;
    out.push(`**${who}**: ${body}`);
  }
  if (out.length === 0) return null;
  if (typeof opts.onStats === 'function') opts.onStats({ turns, tools });
  return `${header}${out.join('\n\n')}\n`;
}

/** 安全调用 measureSessionStorage（契约 S2 做法 1 签名）；任何异常降级为 null 字段。 */
function safeMeasureStorage(engine, ctx) {
  try {
    const s = measureSessionStorage(engine, ctx);
    return s && typeof s === 'object' ? s : null;
  } catch {
    return null;
  }
}

// ---------- Git 漂移锚点 ----------

const GIT_CHAR_BUDGET = 4000;

/** 采集 repo/（存在 .git 时）否则项目根回退的分支/HEAD 短 SHA/status --short/diff --stat；非 Git 环境全 null。 */
export function collectGitInfo(root) {
  const candidate = join(root, 'repo');
  const dir = existsSync(join(candidate, '.git')) ? candidate : root;
  const run = (args) => {
    const r = spawnSync('git', ['--no-optional-locks', '-C', dir, ...args], { encoding: 'utf8', timeout: 15_000 });
    return r.status === 0 ? String(r.stdout ?? '').trim().slice(0, GIT_CHAR_BUDGET) : null;
  };
  const branch = run(['rev-parse', '--abbrev-ref', 'HEAD']);
  if (branch === null) return { dir: null, branch: null, head: null, status: null, diffStat: null };
  return {
    dir,
    branch,
    head: run(['rev-parse', '--short', 'HEAD']),
    status: run(['status', '--short']),
    diffStat: run(['diff', '--stat']),
  };
}

// ---------- LATEST.md 拼装 ----------

/** YAML 标量安全输出：多行走块标量，单行一律单引号（'' 转义），空值 ''。 */
function yamlField(key, value) {
  if (value === null || value === undefined || value === '') return `${key}: ''`;
  const s = String(value);
  if (s.includes('\n')) {
    return `${key}: |-\n${s.split('\n').map((l) => `  ${l}`).join('\n')}`;
  }
  return `${key}: '${s.replace(/'/g, "''")}'`;
}

function fmtKb(file) {
  try { return `${(statSync(file).size / 1024).toFixed(1)}KB`; } catch { return '?KB'; }
}

// —— I-030 归档轻量索引（archive/INDEX.md：一行一班次，最新在底部；rotate 归档时自动追加）——

/** INDEX.md 单元格消毒：竖线/换行一律替换为空格（行格式 | ts | id8 | engine | git_head | topic | handoff |）。 */
function archiveIndexCell(v) {
  return String(v ?? '').replace(/[|\r\n]+/g, ' ').trim();
}

/** .pending-handoff.md 主题首句（INDEX 摘要列）：首个非标记正文行至首个句读，≤80 字。 */
function firstTopicSentence(text, max = 80) {
  for (const rawLine of String(text ?? '').split('\n')) {
    const line = rawLine.trim();
    if (!line || line.startsWith('<!--') || line.startsWith('#') || line.startsWith('---') || line.startsWith('|') || line.startsWith('>') || line.startsWith('```')) continue;
    const cleaned = line.replace(/^[-*+]\s+/, '').replace(/^\d+[.)]\s+/, '').replace(/\*\*/g, '').trim();
    if (!cleaned) continue;
    const m = /^[^。！？!?]*[。！？!?]/.exec(cleaned);
    const sentence = (m ? m[0] : cleaned).trim();
    const arr = Array.from(sentence);
    return arr.length > max ? `${arr.slice(0, max - 1).join('')}…` : sentence;
  }
  return '';
}

/** 归档时同步追加 INDEX.md 单行（同内容幂等跳过；首建时写入表头）。 */
function appendArchiveIndexRow(handoffDir, { ts, id8, engine, gitHead, topic, handoffFile }) {
  const file = join(handoffDir, 'archive', 'INDEX.md');
  let text = '';
  try { text = readFileSync(file, 'utf8'); } catch { /* 首建 */ }
  if (!text.trim()) {
    text = [
      '# 归档轻量索引（一行一班次；rotate.mjs 归档时自动追加，最新在底部；--search 倒序按需检索，永不整篇加载）',
      '',
      '| ts | id8 | engine | git_head | topic | handoff |',
    ].join('\n');
  }
  const line = `| ${archiveIndexCell(ts)} | ${archiveIndexCell(id8)} | ${archiveIndexCell(engine)} | ${archiveIndexCell(gitHead)} | ${archiveIndexCell(topic)} | ${archiveIndexCell(handoffFile)} |`;
  if (text.split('\n').some((l) => l === line)) return false; // 幂等：同班次重跑不重复追加
  const base = text.replace(/\s+$/, '');
  atomicWriteText(file, `${base}\n${line}\n`);
  return true;
}

/** 只读解析 INDEX.md（仅收 ts 形如 YYYY-MM-DD-HHMM 的数据行；返回 Map stamp → { id8, engine, gitHead, topic, handoffFile }）。 */
function readArchiveIndexRows(archiveDir) {
  const map = new Map();
  let text = '';
  try { text = readFileSync(join(archiveDir, 'INDEX.md'), 'utf8'); } catch { return map; }
  const rowRe = /^\|\s*(\d{4}-\d{2}-\d{2}-\d{4})\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|$/;
  for (const line of text.split('\n')) {
    const m = rowRe.exec(line);
    if (!m) continue;
    map.set(m[1], { id8: m[2], engine: m[3], gitHead: m[4], topic: m[5], handoffFile: m[6] });
  }
  return map;
}

/** 归档索引：按 `<ts>-<id8>` 班次分组取最近 5 班（LATEST 恒定 O(1) 入口，archive/ 永不整篇加载）；
 *  INDEX.md 有同班次行时补呈 engine 与主题摘要。 */
function buildArchiveIndex(archiveDir, excludeStamps = new Set()) {
  let files = [];
  try { files = readdirSync(archiveDir).filter((f) => /^\d{4}-\d{2}-\d{2}-\d{4}-.+-(handoff|transcript)\.md$/.test(f)); } catch { return []; }
  const rounds = new Map();
  for (const f of files) {
    const m = /^(\d{4}-\d{2}-\d{2}-\d{4})-(.+)-(handoff|transcript)\.md$/.exec(f);
    if (!m) continue;
    const stamp = `${m[1]}-${m[2]}`;
    if (excludeStamps.has(stamp)) continue;
    const row = rounds.get(stamp) ?? {};
    row[m[3]] = fmtKb(join(archiveDir, f));
    rounds.set(stamp, row);
  }
  const indexRows = readArchiveIndexRows(archiveDir);
  return [...rounds.entries()]
    .sort((a, b) => (a[0] < b[0] ? 1 : -1))
    .slice(0, 5)
    .map(([stamp, row]) => {
      const idx = indexRows.get(stamp);
      const mid = idx ? [idx.engine, idx.topic].filter(Boolean).join(' · ') : '';
      return mid
        ? `- ${stamp} · ${mid} · handoff ${row.handoff ?? '—'} · transcript ${row.transcript ?? '—'}`
        : `- ${stamp} · handoff ${row.handoff ?? '—'} · transcript ${row.transcript ?? '—'}`;
    });
}

/** UTF-8 安全截断（可能以 U+FFFD 收尾，可接受；完整全文永在 archive 快照里）。 */
function truncateUtf8(text, maxBytes) {
  const buf = Buffer.from(text, 'utf8');
  if (buf.length <= maxBytes) return text;
  return `${buf.subarray(0, Math.max(0, maxBytes)).toString('utf8')}…[主观正文超长已截断，完整快照见 archive/]`;
}

/**
 * 拼装 LATEST.md / archive 快照：YAML 机读头 + 主观热记忆（.pending-handoff.md 原文）+ 最近 5 班归档索引。
 * opts: { ts, iso, role, engine, mode, oldSessionId, newSessionId, jsonlPath, storage, git,
 *         subjective, hardFallback, handoffDir, archiveDir, handoffFile, transcriptFile, maxBytes }
 * 返回 markdown 字符串；总体积超 maxBytes（默认 16 KiB）时截主观正文并指路 archive 完整快照。
 */
export function assembleHandoffMarkdown(opts) {
  const maxBytes = opts.maxBytes ?? LATEST_MAX_BYTES;
  const git = opts.git ?? {};
  const storage = opts.storage ?? null;
  const head = [
    '---',
    yamlField('generated_at', opts.iso ?? ''),
    yamlField('rotate_mode', opts.mode ?? 'auto'),
    yamlField('role', opts.role ?? ''),
    yamlField('engine', opts.engine ?? ''),
    yamlField('previous_engine', opts.previousEngine ?? ''),
    yamlField('old_session_id', opts.oldSessionId ?? ''),
    yamlField('new_session_id', opts.newSessionId ?? ''),
    yamlField('old_jsonl_path', opts.jsonlPath ?? ''),
    yamlField('old_storage', storage?.displayLabel ?? ''),
    yamlField('old_db_bytes', storage?.dbBytes ?? ''),
    yamlField('old_jsonl_bytes', storage?.jsonlBytes ?? ''),
    yamlField('git_dir', git.dir ?? ''),
    yamlField('git_branch', git.branch ?? ''),
    yamlField('git_head', git.head ?? ''),
    yamlField('git_status_short', git.status ?? ''),
    yamlField('git_diff_stat', git.diffStat ?? ''),
    yamlField('handoff_snapshot', opts.handoffFile ?? ''),
    yamlField('transcript_snapshot', opts.transcriptFile ?? ''),
    '---',
    '',
    `# 会话新生交接 · ${opts.role ?? '?'} · ${opts.ts ?? ''}`,
    '',
  ].join('\n');

  let subjective;
  if (opts.hardFallback) {
    subjective = [
      '## 客观简报（脚本硬兜底自动生成）',
      '',
      `上一班未在限时内产出合格 \`.pending-handoff.md\`，本节由脚本按客观事实代笔；**请先阅读清洗稿 archive/ 内本轮 transcript，补写本文件的主观段落，再执行 node ${shellSingleQuote(opts.rotateScriptPath || resolveStarterRotatePath(opts.root ?? null, opts.rosterMode ?? null))} ${opts.role} --complete**。`,
      '',
      `- Git 漂移锚点见 YAML 头（branch/head/status/diffstat），接棒后先 \`git status\` 核对。`,
      `- 清洗稿：${opts.transcriptFile ? `archive/${opts.transcriptFile}` : '（本轮无可用 transcript，未生成）'}`,
      `- 上一班主观交接：无（硬兜底）。`,
    ].join('\n');
  } else {
    subjective = [
      '<!-- 以下为上一班会话自写的主观热记忆（来自 .pending-handoff.md，质检吸收后原文保留） -->',
      '',
      String(opts.subjective ?? '').trim() || '（上一班未留正文）',
    ].join('\n');
  }

  const indexLines = buildArchiveIndex(opts.archiveDir ?? join(opts.handoffDir ?? '.', 'archive'));
  const foot = [
    '',
    '## 归档索引（最近 5 班；按需 grep、永不整篇加载）',
    '',
    ...(indexLines.length ? indexLines : ['（暂无更早归档）']),
    '',
  ].join('\n');

  const budget = Math.max(0, maxBytes - utf8Len(head) - utf8Len(foot) - 64);
  const body = truncateUtf8(subjective, budget);
  return `${head}${body}\n${foot}`;
}

/** 旧 ID 前 8 位（归档文件名用；非法字符消毒，缺 ID 用 nosess）。 */
function sessionId8(nativeId) {
  const s = String(nativeId ?? '').replace(/[^A-Za-z0-9._-]/g, '');
  return s ? s.slice(0, 8) : 'nosess';
}

function archiveStamp(now = new Date()) {
  const p = (n) => String(n).padStart(2, '0');
  return `${now.getFullYear()}-${p(now.getMonth() + 1)}-${p(now.getDate())}-${p(now.getHours())}${p(now.getMinutes())}`;
}

/**
 * I-090 纯辅助（只读零写入）：在 archive/ 内查找同 oldId8、maxAgeMs（默认 15 分钟）内生成、且包含
 * 「上一班自写主观热记忆」标记（SUBJECTIVE_ARCHIVE_MARKER，硬兜底代笔快照无此标记）的交接快照；
 * 命中多个取 mtime 最新。返回 { name, path, text, mtimeMs } 或 null（无命中/目录不可读/参数非法）。
 * cmdForce 在限时未产出 .pending-handoff.md 时据此复用近期完整主观归档，避免无谓硬兜底。
 */
export function findRecentSubjectiveArchive(handoffDir, oldId8, nowMs, maxAgeMs = 15 * 60_000) {
  const id8 = String(oldId8 ?? '');
  if (!id8 || id8 === 'nosess') return null;
  let names = [];
  try {
    names = readdirSync(join(handoffDir, 'archive')).filter((f) => f.endsWith(`-${id8}-handoff.md`));
  } catch {
    return null;
  }
  let best = null;
  for (const name of names) {
    let st;
    try { st = statSync(join(handoffDir, 'archive', name)); } catch { continue; }
    if (!st.isFile()) continue;
    const age = nowMs - st.mtimeMs;
    if (age < 0 || age > maxAgeMs) continue;
    let text = '';
    try { text = readFileSync(join(handoffDir, 'archive', name), 'utf8'); } catch { continue; }
    if (!text.includes(SUBJECTIVE_ARCHIVE_MARKER)) continue;
    if (!best || st.mtimeMs > best.mtimeMs) best = { name, path: join(handoffDir, 'archive', name), text, mtimeMs: st.mtimeMs };
  }
  return best;
}

/**
 * I-090 纯函数：从归档快照全文剥离 YAML 头与「归档索引」尾，提取主观热记忆正文（trim 后；
 * 无标记返回空串）。与 assembleHandoffMarkdown 的快照结构严格对齐。
 */
function extractSubjectiveFromSnapshot(text) {
  const s = String(text ?? '');
  const start = s.indexOf(SUBJECTIVE_ARCHIVE_MARKER);
  if (start < 0) return '';
  const lineEnd = s.indexOf('\n', start);
  if (lineEnd < 0) return '';
  let body = s.slice(lineEnd + 1);
  const footIdx = body.indexOf('## 归档索引');
  if (footIdx >= 0) body = body.slice(0, footIdx);
  return body.trim();
}

// ---------- .inbox/ 信箱冲刷 ----------

/**
 * 079 S7（D-022）兼容包装：以 `migrateLegacyHandoffs` + `kickMail` 取代旧 `.inbox/` 直投——旧信箱/旧暂存
 * 一律迁入邮局 work/mail/<role>/（幂等），并写 .kick 唤醒投递员异步投递；本函数不再直投任何终端。
 * 保留导出与返回结构（flushed/failed/corrupt/remaining）供既有调用方零改动：flushed=迁移封数、
 * corrupt=坏信留置数（坏信不删）、failed=0（邮局不丢信，留局交投递员/看门狗补投）、remaining=0。
 */
export function flushInboxQueue(root, role, _term, opts = {}) {
  let migrated = { letters: 0, stashes: 0, skipped: 0 };
  try { migrated = migrateLegacyHandoffs(root, role); } catch { /* 迁移失败按零计（信留原位不丢，下轮重试） */ }
  try { kickMail(root, role); } catch { /* kick 失败不阻塞（watchdog/服务端 tick 兑底） */ }
  if (migrated.letters > 0 || migrated.skipped > 0) {
    (opts.onLog ?? (() => {}))('.inbox 迁移入邮局', `${migrated.letters} 封${migrated.skipped ? `，坏信留置 ${migrated.skipped}` : ''}（已唤醒投递员）`);
  }
  return { flushed: migrated.letters, failed: 0, corrupt: migrated.skipped, remaining: 0 };
}

/**
 * 081 S6（I-134 / AT9）：新生结束或撤回时作废该 role 尚未读的 rotate 通知（写作指令/接棒首句）。
 * 只动 queue/ 里 from=rotate 且仍可安全处置的 queued/escalated 信：移 dead/ 并记固定原因码，
 * 记录保留可查（不物理删除）。已经 read（delivered）、在途 sending/claimed、以及其它发件人的信
 * 一律不动——在途信交给投递状态机自行结算，绝不与投递员抢同一封。
 */
export function expirePendingRotateMail(root, role, reason) {
  const out = { expired: [], skipped: [] };
  let letters = [];
  try { letters = listQueue(root, role); } catch { return out; }
  for (const letter of letters) {
    if (String(letter.from ?? '') !== 'rotate') continue;
    if (letter.state !== 'queued' && letter.state !== 'escalated') { out.skipped.push(letter.id); continue; }
    let dead = null;
    try {
      dead = transitionMail(root, role, letter.id, {
        state: 'dead', deadReason: reason, holdReason: null, holdSince: null, escalatedAt: null,
      }, 'dead');
    } catch { dead = null; }
    if (!dead || String(dead.state) !== 'dead') { out.skipped.push(letter.id); continue; }
    try { appendMailLog(root, role, 'dead', { from: letter.from ?? '', to: role, id: letter.id, reason }); } catch { /* 日志失败不改变信状态 */ }
    out.expired.push(letter.id);
  }
  return out;
}

// ---------- 权限矩阵（D-014 分级介入铁律） ----------

/** M 模式 leader 在 rotating_blocked 下仅可介入的下属席位。 */
const LEADER_INTERVENE_TARGETS = Object.freeze(new Set(['supervisor', 'verifier']));

/**
 * canIntervene 真值表（纯函数；fromRole/inHc 由 CLI 经 $HC_TERMINAL_ID + roster + /proc 祖先链解析，无后门）：
 *   - human（宿主机，任何 inHc）→ 全权（prepare/exec/complete/force/cancel × 任何目标 × 任何生命周期）；
 *   - prepare/exec/complete → 仅目标角色自身（新会话接棒 --complete 亦即 self）；
 *   - force/cancel → 目标 rotating 时仅 human；rotating_blocked 时 human + M 模式 leader×(supervisor|verifier)；
 *     supervisor/verifier 永无权解除/强切任何席位（含自身非 prepare/exec 场景）；自身 force/cancel 亦拒绝
 *     （D-014：正常 rotating 仅新会话完工或 human 可解除）。
 */
export function canIntervene(fromRole, inHc, targetRole, mode, lifecycle, action) {
  if (fromRole === 'human') return true; // 宿主机 human 全权（inHc 仅记录性参数：身份解析器只会以 inHc=false 产生 human）
  const self = fromRole === targetRole;
  if (action === 'prepare' || action === 'exec' || action === 'complete') return self;
  if (action === 'force' || action === 'cancel') {
    if (mode === 'M' && fromRole === 'leader' && LEADER_INTERVENE_TARGETS.has(targetRole) && lifecycle === 'rotating_blocked') return true;
    return false;
  }
  return false;
}

// ---------- 身份解析（沿用 send.mjs 既有做法，无后门） ----------

// 085 S4（D6）：canIntervene 真值表保持既有六参文本与语义逐字不变（078 AT6a 静态锚定），
// 通过重绑包装增加可选 fromPosition / targetPosition：force/cancel 按职位比对，
// 使 M 模式 leader 在 rotating_blocked 下可介入 supervisor2 / 自定义 verifier 等成员；
// 未传职位时完全回落名字，旧调用零变化。prepare/exec/complete 仍严格按名字 self 判定。
const canInterveneByName = canIntervene;
canIntervene = function canInterveneWithPosition(
  fromRole, inHc, targetRole, mode, lifecycle, action, fromPosition = null, targetPosition = null,
) {
  if (action !== 'force' && action !== 'cancel') {
    return canInterveneByName(fromRole, inHc, targetRole, mode, lifecycle, action);
  }
  return canInterveneByName(
    fromPosition || fromRole,
    inHc,
    targetPosition || targetRole,
    mode,
    lifecycle,
    action,
  );
};

/**
 * 调用方身份：1) $HC_TERMINAL_ID → roster 直查/hc get 比对（S 模式 agent 在自身终端内即由此判出）；
 * 2) env 被清空时经 /proc 祖先链与 hc ls 反查（resolveFromProcAncestry）；3) 均不在任何已绑定终端内
 * ⇒ 一律宿主机 human（S/M 同权，覆盖宿主 SSH 与 :7320 面板经 buildRotateChildEnv() 剥离
 * HC_TERMINAL_ID 的触发路径）。终端内「未映射终端」仍不得视作 human。不引入任何可由调用方
 * 随意设置从而冒充 human 的环境变量或参数。
 */
async function resolveCallerIdentity(roster) {
  const selfTid = process.env.HC_TERMINAL_ID;
  if (selfTid) {
    const directHit = roster.members.find((m) => m.role !== 'human' && m.hcTerm && m.hcTerm === selfTid);
    if (directHit) return { role: directHit.role, inHc: true, via: 'env_direct' };
    const g = hc(['get', selfTid], 10_000);
    if (!g.error && g.status === 0) {
      try {
        const j = JSON.parse(g.out);
        const hit = roster.members.find((m) => m.role !== 'human' && m.hcTerm && (m.hcTerm === j.name || m.hcTerm === j.address));
        if (hit) return { role: hit.role, inHc: true, via: 'env_hc_get' };
        return { role: String(j.name ?? selfTid), inHc: true, via: 'env_unmapped', unmapped: true };
      } catch { /* 落到 proc 链 */ }
    }
  }
  const procHit = await resolveFromProcAncestry(roster);
  if (procHit) return { role: procHit.role, inHc: true, via: 'proc' };
  return { role: 'human', inHc: false, via: 'host' };
}

// ---------- 原壳手术工具（隔离 run-session.sh / roster 第 4 列 / 会话参数剥离） ----------

function shellSingleQuote(s) {
  return `'${String(s ?? '').replace(/'/g, `'\\''`)}'`;
}

/** 极小 shell 词切分（面向 agent-panel write_launch_script 生成的单引号风格 exec 行）。 */
function shellSplit(line) {
  const out = [];
  let cur = '';
  let q = null;
  let esc = false;
  let has = false;
  for (const ch of String(line ?? '')) {
    if (esc) { cur += ch; esc = false; continue; }
    if (q === "'") { if (ch === "'") q = null; else cur += ch; continue; }
    if (q === '"') { if (ch === '"') q = null; else if (ch === '\\') esc = true; else cur += ch; continue; }
    if (ch === `'` || ch === '"') { q = ch; has = true; continue; }
    if (ch === '\\') { esc = true; has = true; continue; }
    if (/\s/.test(ch)) { if (cur || has) { out.push(cur); cur = ''; has = false; } continue; }
    cur += ch;
    has = true;
  }
  if (cur || has) out.push(cur);
  return out;
}

/** 从 argv 词符中剥离旧原生会话参数（旗标=值／旗标 值／subcommand <id> 三种形状全剥；规则来自 engines.json sessionArg）。 */
export function stripSessionArgs(engine, tokens) {
  const toks = tokens.map(String);
  const out = [];
  const shape = getSessionArgSpec(engine);
  const allFlags = getAllSessionFlags();
  const subcommandValueFlags = new Set(Array.isArray(shape?.valueFlags) ? shape.valueFlags : []);
  const subWord = shape?.kind === 'subcommand' ? (shape.word || 'resume') : null;
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i];
    const flagHit = allFlags.find((f) => tok === f || tok.startsWith(`${f}=`));
    if (flagHit) {
      if (tok === flagHit) i++; // 旗标与值分离：连旧 id 一起剥除
      continue;
    }
    if (subWord && tok === subWord) {
      // subcommand（如 codex resume）：剥子命令词与其后首个裸词符（旧 id）；其间旗标（含值）原样保留
      let j = i + 1;
      let droppedId = false;
      while (j < toks.length) {
        const t2 = toks[j];
        if (t2.startsWith('-')) {
          out.push(t2);
          j++;
          if (subcommandValueFlags.has(t2) && j < toks.length) { out.push(toks[j]); j++; }
          continue;
        }
        if (!droppedId) { droppedId = true; j++; continue; } // 旧 id 剥除
        out.push(t2);
        j++;
      }
      i = j;
      continue;
    }
    out.push(tok);
  }
  return out;
}

/** 全新会话的会话参数词符（回写 run-session.sh 用；形状来自 engines.json sessionArg）。 */
export function sessionArgsFor(engine, nativeId) {
  const shape = getSessionArgSpec(engine) ?? { kind: 'flag', flag: '--resume' };
  return shape.kind === 'subcommand' ? [shape.word || 'resume', String(nativeId)] : [shape.flag || '--resume', String(nativeId)];
}

/** 推导全新宿主启动命令：优先使用 engines.json 权威 launchCmd（按 fullAccess 选档），
 *  若自定义注册表缺 launchCmd 则回退 resumeCmd 剥参，未知引擎回退旧 fgArgv 剥参。 */
function freshLaunchCommand(engine, fgArgv, fullAccess, opts = {}) {
  const disableNative = Boolean(opts?.disableNativeSubagents);
  const launchToks = launchArgvTokens(engine, fullAccess, { disableNativeSubagents: disableNative });
  if (launchToks && launchToks.length) {
    const stripped = stripDisableNativeSubagentFlags(
      '*',
      stripModelEffortArgs(engine, stripSessionArgs(engine, launchToks)),
    ).filter(Boolean);
    const cmdToks = disableNative
      ? appendDisableNativeSubagentFlags(engine, stripped, true)
      : stripped;
    if (cmdToks.length) return cmdToks.map(shellSingleQuote).join(' ');
  }
  const tpl = getEngineSpec(engine)?.resumeCmd;
  const raw = (fullAccess ? tpl?.fullAccess : tpl?.standard) || tpl?.standard || null;
  if (raw) {
    const stripped = stripDisableNativeSubagentFlags(
      '*',
      stripModelEffortArgs(engine, stripSessionArgs(engine, raw.split(/\s+/))),
    ).filter(Boolean);
    const cmdToks = disableNative
      ? appendDisableNativeSubagentFlags(engine, stripped, true)
      : stripped;
    if (cmdToks.length) return cmdToks.map(shellSingleQuote).join(' ');
  }
  const stripped = stripDisableNativeSubagentFlags(
    '*',
    stripModelEffortArgs(engine, stripSessionArgs(engine, String(fgArgv ?? '').trim().split(/\s+/).filter(Boolean))),
  ).filter(Boolean);
  const kept = disableNative
    ? appendDisableNativeSubagentFlags(engine, stripped, true)
    : stripped;
  return kept.length ? kept.map(shellSingleQuote).join(' ') : null;
}

/**
 * 识别隔离实例 run-session.sh（对齐 revive.resolveIsolatedReviveCommand 的标签来源，本地最小实现防循环依赖）。
 * I-186（088 S20）：除前台 `fgArgv` 外也扫主进程 `argv`——`hcGet` 返回的对象两者都带，而 `revive.mjs`
 * 一直两者都扫；只扫 `fgArgv` 会让同一隔离实例「复活认得出、重生认不出」，从而改走宿主默认启动命令、丢隔离账号。
 */
export function resolveInstanceScript(labels, fgArgv, argv = '') {
  const instDir = typeof labels?.['agent_panel.instance_dir'] === 'string' ? labels['agent_panel.instance_dir'].trim() : '';
  if (instDir) {
    const scriptPath = join(instDir, 'run-session.sh');
    if (existsSync(scriptPath)) return { scriptPath, instanceDir: instDir };
  }
  const m = /(\/[^\s'"]+run-session\.sh)\b/.exec(`${fgArgv ?? ''} ${argv ?? ''}`);
  if (m && existsSync(m[1])) return { scriptPath: m[1], instanceDir: dirname(m[1]) };
  return null;
}

/**
 * 重写 run-session.sh 的 exec 行：剥离旧会话参数与旧模型/思考参数；newId 非空时写入新 --conversation/--resume；
 * extraArgs 非空时追加新模型/思考参数（按原 Agent 重生注入继承 model/effort 的唯一改写点，两次调用传同一
 * extraArgs 保幂等）。隔离目录 instance_dir 原位不改名（D-014 铁律）；env export 行零改动（保留全部隔离环境）。
 */
export function rewriteRunSessionScript(engine, scriptPath, newId, extraArgs = [], opts = {}) {
  const text = readFileSync(scriptPath, 'utf8');
  const lines = text.split('\n');
  let idx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (/^exec\s+/.test(lines[i])) { idx = i; break; }
  }
  if (idx < 0) return { ok: false, reason: 'run-session.sh 无 exec 行' };
  const toks = stripDisableNativeSubagentFlags(
    '*',
    stripModelEffortArgs(engine, stripSessionArgs(engine, shellSplit(lines[idx].slice(5)).filter(Boolean))),
  ).filter(Boolean);
  const finalToks = newId ? [...toks, ...sessionArgsFor(engine, newId)] : toks;
  const withExtra = extraArgs.length ? [...finalToks, ...extraArgs.map(String)] : finalToks;
  const withDisable = opts?.disableNativeSubagents
    ? appendDisableNativeSubagentFlags(engine, withExtra, true)
    : withExtra;
  const wrappedToks = wrapPaneLaunchArgv(engine, withDisable);
  if (!wrappedToks.length) return { ok: false, reason: 'exec 行剥参会话参数后为空' };
  const paneEnv = paneFullAccessFlagsEnv(engine);
  const paneEnvKeys = Object.keys(paneEnv);
  const filteredLines = [];
  let execIdx = -1;
  for (let i = 0; i < lines.length; i++) {
    if (i === idx) {
      execIdx = filteredLines.length;
      filteredLines.push(`exec ${wrappedToks.map(shellSingleQuote).join(' ')}`);
      continue;
    }
    if (paneEnvKeys.some((k) => lines[i].startsWith(`export ${k}=`))) {
      continue;
    }
    filteredLines.push(lines[i]);
  }
  if (paneEnvKeys.length && execIdx >= 0) {
    const exportLines = paneEnvKeys.map((k) => `export ${k}=${shellSingleQuote(paneEnv[k])}`);
    filteredLines.splice(execIdx, 0, ...exportLines);
  }
  atomicWriteText(scriptPath, filteredLines.join('\n'));
  return { ok: true };
}

/** 仅同步隔离 run-session.sh exec 行的硬关原生子代理参数（保留现有会话/模型/export 不变；无变化不写盘）。 */
export function syncRunSessionDisableFlags(engine, scriptPath, disableNative) {
  const text = readFileSync(scriptPath, 'utf8');
  const lines = text.split('\n');
  let idx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (/^exec\s+/.test(lines[i])) { idx = i; break; }
  }
  if (idx < 0) return { ok: false, changed: false, reason: 'run-session.sh 无 exec 行' };
  const origToks = shellSplit(lines[idx].slice(5)).filter(Boolean);
  const stripped = stripDisableNativeSubagentFlags('*', origToks).filter(Boolean);
  const nextToks = disableNative ? appendDisableNativeSubagentFlags(engine, stripped, true) : stripped;
  if (nextToks.length === origToks.length && nextToks.every((t, i) => t === origToks[i])) {
    return { ok: true, changed: false };
  }
  if (!nextToks.length) return { ok: false, changed: false, reason: 'exec 行剥参后为空' };
  const nextLines = lines.slice();
  nextLines[idx] = `exec ${nextToks.map(shellSingleQuote).join(' ')}`;
  atomicWriteText(scriptPath, nextLines.join('\n'));
  return { ok: true, changed: true };
}

/**
 * D2 / C154 二.3 ①：启动命令纯计算（零文件 I/O）——原 execSurgery 的 iso1 / 宿主五分支 + claude 收尾
 * 原样搬移。隔离脚本剥参重写 rewriteRunSessionScript(...) 由调用方先行落盘；本函数只接收 iso1 元数据。
 * fgArgv 严格取停旧前快照，labels 严格取停旧后快照；hostHome 仅测试注入，缺省读宿主 HOME。
 * 返回 { ok: true, cmd, reason: null } 或 { ok: false, cmd: null, reason }。
 */
export function buildRelaunchCommand({
  engine,
  launchEngine = engine,
  crossEngine = false,
  explicitAgentChoice = false,
  iso1 = null,
  fgArgv = '',
  labels = {},
  fullAccess = true,
  disableNative = false,
  extraArgs = [],
  hostHome = null,
  shimsDir = null,
  agyDefaultHome,
  mailInject = null,
} = {}) {
  let cmd;
  if (iso1) {
    // 隔离实例：脚本已由调用方剥参重写；这里只拼经原壳 shell 重跑的命令（保留全部 env）。
    const paneEnv = paneEnvPrefix(engine);
    const baseIsoCmd = `bash ${shellSingleQuote(iso1.scriptPath)}`;
    cmd = paneEnv ? `${paneEnv} ${baseIsoCmd}` : baseIsoCmd;
  } else {
    // 宿主默认：停旧后前台已是 shell；跨引擎用目标引擎 resumeCmd 模板，原引擎从停旧前 fgArgv 剥参推导
    const baseCmd = crossEngine
      ? freshLaunchCommand(launchEngine, null, fullAccess, { disableNativeSubagents: disableNative })
      : freshLaunchCommand(engine, fgArgv, fullAccess, { disableNativeSubagents: disableNative });
    if (!baseCmd) return { ok: false, cmd: null, reason: '无可用全新启动命令' };
    const withArgs = extraArgs.length ? `${baseCmd} ${extraArgs.map(shellSingleQuote).join(' ')}` : baseCmd;
    const wrappedCmd = wrapPaneLaunchCommand(launchEngine, withArgs);
    const paneEnv = paneEnvPrefix(launchEngine);
    const paneWrappedCmd = paneEnv ? `${paneEnv} ${wrappedCmd}` : wrappedCmd;
    if (crossEngine && launchEngine !== 'agy') {
      // A6：跨引擎到非 agy——启动命令前置宿主 HOME + AGY 隔离变量清理（env 前缀只作用于启动进程，不改常驻 shell）；
      // 目标为 claude 时 env 赋值列内合并建议关闭变量（C077）并追加 --settings。
      cmd = `${crossEngineLaunchPrefix(launchEngine, hostHome)} ${paneWrappedCmd}${launchEngine === 'claude' ? ` ${CLAUDE_SUGGESTION_SETTINGS_ARGS}` : ''}`;
      // I-216：零拷贝 shim 引擎跨引擎启动同样保证 shims 在 PATH 首位（不赌旧壳 PATH 顺序）。
      cmd = applyHostAccountEnvironment(cmd, launchEngine, { hostHome, shimsDir });
    } else if (!crossEngine && engine === 'agy' && !explicitAgentChoice) {
      // A6：按原 Agent 重生且无实例脚本——有 codinghub.agy_home 标签时按标签重建鉴权环境（标签由 watchdog
      // 每轮校准，指针/进程死亡前后均以标签为准）。I-216：无标签时按 agy 默认账号指针显式拉起（或 shim
      // PATH 置顶），不再让换壳后的 ~/.bashrc PATH 乱序绕过 shim。I-123：显式换 Agent 不走标签分支。
      const agyLabel = (labels ?? {})['codinghub.agy_home'] ?? null;
      cmd = agyLabel
        ? rebuildAgyLaunchCommand(paneWrappedCmd, agyLabel, hostHome)
        : applyHostAccountEnvironment(paneWrappedCmd, 'agy', { hostHome, shimsDir, agyDefaultHome });
    } else if (launchEngine === 'agy') {
      // I-216：换 Agent 到 agy（跨引擎或显式同引擎）——按当前默认账号指针显式拉起；指针缺失/指向宿主时
      // 走 shim PATH 置顶。绝不沿用旧 codinghub.agy_home 标签（I-123），也绝不赌旧壳 PATH。
      cmd = applyHostAccountEnvironment(paneWrappedCmd, 'agy', { hostHome, shimsDir, agyDefaultHome });
    } else if (launchEngine === 'claude') {
      // C077：claude 直接命令路径——shell 赋值前缀 + --settings 关闭提示建议。
      cmd = wrapClaudeNoSuggestionCommand(paneWrappedCmd);
      // I-216：零拷贝 shim 引擎保证 shims 在 PATH 首位。
      cmd = applyHostAccountEnvironment(cmd, launchEngine, { hostHome, shimsDir });
    } else {
      cmd = applyHostAccountEnvironment(paneWrappedCmd, launchEngine, { hostHome, shimsDir });
    }
  }
  if (iso1 && launchEngine === 'claude') {
    // C077：隔离脚本路径——只在 `bash '<run-session.sh>'` 调用前加赋值前缀（脚本文件与 exec 行零触碰，D-014）。
    cmd = prefixClaudeNoSuggestionCommand(cmd);
  }
  // 092 S8：邮局通道注入（argv 含 --settings JSON 合并 / -ne 剥离、env 赋值前缀；null 时逐字节零变化）。
  if (mailInject) {
    cmd = applyMailInjectToCommand(cmd, mailInject);
  }
  return { ok: true, cmd, reason: null };
}

/** 原子回写 roster.md 原生会话id列（updateRosterMember 薄包装，严格跳过 HTML 注释块）。 */
export function updateRosterNativeId(root, role, newNativeId, onLog = () => {}) {
  try {
    const res = updateRosterMember(root, role, { nativeId: newNativeId });
    if (!res.ok) {
      if (!res.matched && res.error && res.error.includes('未找到非注释')) {
        onLog(`${role} roster 第 4 列回写未命中`, '未找到非注释目标行');
      } else {
        onLog(`${role} roster 第 4 列回写失败`, res.error || '回写失败');
      }
      return false;
    }
    onLog(`${role} roster 第 4 列回写`, `原生会话id → ${String(newNativeId).slice(0, 12)}…`);
    return true;
  } catch (e) {
    onLog(`${role} roster 第 4 列回写失败`, e.message);
    return false;
  }
}

/**
 * 原子回写 roster.md 引擎与原生会话id列（updateRosterMember 薄包装；换指定 Agent 重生专用）。
 */
export function updateRosterEngineAndNativeId(root, role, targetEngine, newNativeId, onLog = () => {}) {
  try {
    const res = updateRosterMember(root, role, { engine: targetEngine, nativeId: newNativeId });
    if (!res.ok) {
      if (!res.matched && res.error && res.error.includes('未找到非注释')) {
        onLog(`${role} roster 第 2/4 列回写未命中`, '未找到非注释目标行');
      } else {
        onLog(`${role} roster 第 2/4 列回写失败`, res.error || '回写失败');
      }
      return false;
    }
    onLog(`${role} roster 第 2/4 列回写`, `引擎 → ${targetEngine}、原生会话id → ${String(newNativeId).slice(0, 12)}…`);
    return true;
  } catch (e) {
    onLog(`${role} roster 第 2/4 列回写失败`, e.message);
    return false;
  }
}

/** LATEST.md YAML 头 new_session_id 回填（只动首个 YAML 块，正文零触碰）。 */
function patchLatestNewSessionId(handoffDir, newId) {
  const file = join(handoffDir, 'LATEST.md');
  let text;
  try { text = readFileSync(file, 'utf8'); } catch { return false; }
  const end = text.indexOf('\n---', 4); // 首个 YAML 块结束
  const headEnd = end < 0 ? text.length : end;
  const head = text.slice(0, headEnd).replace(/^new_session_id:.*$/m, `new_session_id: '${String(newId).replace(/'/g, "''")}'`);
  if (head === text.slice(0, headEnd)) return false;
  atomicWriteText(file, head + text.slice(headEnd));
  return true;
}

// ---------- 核心手术（先落盘全部文件，再动进程） ----------

function isShellFg(fgArgv) {
  return !fgArgv || /(^|[\s/])(sh|bash|zsh|fish|dash)\b/.test(String(fgArgv));
}

/** I-065 纯辅助：目标引擎是否已在前台运行——argv 命中 matchArgv，或（herdrNative）status.app
 *  大小写不敏感命中 hcAgent / hcAgentAliases（防 argv 被包装器遮挡时误判未启动而重发命令）。 */
export function isTargetEngineRunning(g, spec) {
  if (g?.error) return false;
  if (spec?.argvRe?.test(g.fgArgv || '') === true) return true;
  if (spec?.kind === 'herdrNative') {
    const app = String(g?.status?.app ?? '').trim().toLowerCase();
    if (app === '') return false;
    if (app === String(spec.hcAgent ?? '').toLowerCase()) return true;
    return Array.isArray(spec.hcAgentAliases) && spec.hcAgentAliases.some((a) => String(a).toLowerCase() === app);
  }
  return false;
}

/** I-065 纯辅助：确证空闲 shell——无错且 status == null（无任何活 TUI 状态），且前台 pid 即终端主
 *  pid 或 argv 是 shell（防对活 TUI 误判空闲而重发/回滚；status 非空即有引擎态，绝不放行）。 */
export function isConfirmedIdleShell(g) {
  return !g?.error && g?.status == null && ((g.fgPid != null && g.pid != null && Number(g.fgPid) === Number(g.pid)) || isShellFg(g.fgArgv));
}

/** I-059：PTY slave 直写复位序列（真实 ESC 控制字节；经 /proc/<shellPid>/fd/1 直写终端主 shell）：
 *  关闭 SGR/X10/Any-Event 鼠标上报（?1000l/?1002l/?1003l/?1006l）、焦点上报（?1004l）、bracketed paste
 *  （?2004l）、Kitty keyboard protocol 清零+弹栈（=0;1u/<99u）、modifyOtherKeys（>4;0m）、备屏（?1049l）
 *  并恢复光标（?25h）。 */
export const SHELL_PTY_RESET_SEQ = '\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h';
/** I-059：同一序列的 bash printf 形参形态——源码与发送文本零真实 0x1B 字节（`\\033` 四字符交由目标 shell
 *  内 printf 解释），供 wrapShellResetCommand 纯 ASCII 化。 */
export const SHELL_PTY_RESET_PRINTF = '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h';
/** 兼容旧导出名（阶段 045 起既有测试/调用方使用）：值与 SHELL_PTY_RESET_PRINTF 完全一致。 */
export const SHELL_RESET_PRINTF_ARG = SHELL_PTY_RESET_PRINTF;

/**
 * I-053→I-059：停旧回壳后的启动命令统一包一层 printf PTY 彻底复位——关闭鼠标/焦点上报、bracketed
 * paste、Kitty keyboard protocol、modifyOtherKeys、备屏并恢复光标，彻底取代旧 `hc keys ctrl+u` 清残余
 * 草稿（Kitty 键盘协议增强态下 ctrl+u 会回显 `7;5u` 污染 bash 命令行）。纯 ASCII：复位序列以 \\033 交由
 * 目标 shell 内 printf 解释（发送文本零真实 0x1B 字节），以 `;` 而非 `&&` 串联（复位失败也不阻断启动）；
 * 前导空格由外层 hc send 原样保留，防命令进 ~/.bash_history。配套 PTY 直写 + SIGINT 见 resetShellPty。
 */
export function wrapShellResetCommand(cmd) {
  return ` printf '${SHELL_RESET_PRINTF_ARG}' ; ${cmd}`;
}

/** I-059：PTY 复位 settle 等待——ROTATE_PTY_SETTLE_MS 显式覆盖；pollMs ≤ 50（测试注入）默认 0，运行态 120ms。 */
function defaultPtySettleMs() {
  if (process.env.ROTATE_PTY_SETTLE_MS !== undefined) return Math.max(0, Number(process.env.ROTATE_PTY_SETTLE_MS) || 0);
  return POLL_MS() <= 50 ? 0 : 120;
}

/**
 * I-059：PTY 彻底复位——停旧回壳后、重发启动命令前对常驻 shell 执行：
 *  1) 直写 SHELL_PTY_RESET_SEQ 到 PTY slave（默认 /proc/<shellPid>/fd/1；deps.writePty 可注入；
 *     ROTATE_PTY_RESET_TARGET 仅供测试把序列落到指定文件；ROTATE_DISABLE_PTY_WRITE=1 跳过写入）；
 *  2) 发 SIGINT 令 bash readline 丢弃缓冲脏字（交互 bash 不退出）——只发 SIGINT，永不 TERM/KILL，
 *     为 stopOldForeground「不换壳红线」（主 shell 不得收停旧梯度信号）在复位窗口内的唯一例外。
 * 红线与护栏：
 *  - guard：仅整数且 >1 且非自身进程的 pid 才动作；
 *  - 默认路径（deps.writePty 未注入）先 readlink /proc/<pid>/fd/1，非 PTY（/dev/null、pipe、pid 不存在
 *    等）整段静默跳过——无 readline 本就无需清行，防误伤非 shell 真实进程；
 *  - HC_BIN 已设置（头注释「可注入测试开关」标记）时默认路径零真实副作用（零 /proc 写、零 kill）；
 *    经 deps.writePty / deps.signalPid 注入的实现不受 HC_BIN 影响、照常调用（单测实证序列与 SIGINT 回调）；
 *  - 任何异常（ENOENT/EACCES/ESRCH/EPERM 等）静默忽略，绝不中断主流程，也绝不产生任何 hc 调用
 *    （手术「首发即启动命令」时序不变式依赖此点）。
 */
export function resetShellPty(shellPid, deps = null) {
  const d = deps ?? buildDefaultDeps();
  const pid = Number(shellPid);
  if (!Number.isInteger(pid) || pid <= 1 || pid === process.pid) return;
  const injectedWritePty = typeof d.writePty === 'function' ? d.writePty : null;
  const injectedSignalPid = typeof d.signalPid === 'function' && d.signalPid !== defaultSignalPid ? d.signalPid : null;
  // 测试注入：显式设置 ROTATE_PTY_RESET_TARGET 时把序列写到该文件，不探测 /proc（生产不设置即零影响）。
  const injectTarget = String(process.env.ROTATE_PTY_RESET_TARGET ?? '').trim();
  const testHarness = Boolean(process.env.HC_BIN);
  let acted = false;
  try {
    if (injectedWritePty) {
      if (process.env.ROTATE_DISABLE_PTY_WRITE !== '1') {
        injectedWritePty(pid, SHELL_PTY_RESET_SEQ);
        acted = true;
      }
    } else if (injectTarget) {
      if (process.env.ROTATE_DISABLE_PTY_WRITE !== '1') {
        writeFileSync(injectTarget, SHELL_PTY_RESET_SEQ);
        acted = true;
      }
    } else if (!testHarness && process.env.ROTATE_DISABLE_PTY_WRITE !== '1') {
      // 默认写路径：fd/1 非 PTY（/dev/null、pipe、pid 不存在等）一律静默跳过（不写不发）
      let fd1 = null;
      try { fd1 = readlinkSync(`/proc/${pid}/fd/1`); } catch { return; }
      if (!/^\/dev\/(pts\/\d+|tty|console)/.test(fd1)) return;
      writeFileSync(`/proc/${pid}/fd/1`, SHELL_PTY_RESET_SEQ);
      acted = true;
    }
    if (injectedSignalPid) {
      injectedSignalPid(pid, 'SIGINT');
      acted = true;
    } else if (!testHarness) {
      (typeof d.signalPid === 'function' ? d.signalPid : defaultSignalPid)(pid, 'SIGINT');
      acted = true;
    }
    if (acted) (typeof d.sleep === 'function' ? d.sleep : sleep)((typeof d.ptySettleMs === 'function' ? d.ptySettleMs : defaultPtySettleMs)());
  } catch { /* 静默：复位失败绝不阻塞手术主流程 */ }
}

/**
 * 092 S（R1-2 ①）：默认只读读屏原语（deps.hcRead）。生产真实环境直接 `hc read <term>` 取实屏文本，
 * 供 execSurgery 在 Codex TUI 刚 /model + s 切换模型（未发新轮次）时从屏幕继承真实模型/档位。
 * HC_BIN 置位 = 历史隔离单测（假 hc + HC_CALL_LOG）：默认返回 ''，避免多出额外 hc 调用；
 * 调用方仍可显式注入 deps.hcRead 覆盖。失败（非 0 / 抛错）一律 ''，绝不抛错。
 */
function defaultHcRead(term) {
  if (process.env.HC_BIN) return '';
  try {
    const r = hc(['read', String(term)]);
    if (!r || r.status !== 0) return '';
    const out = String(r.out ?? '');
    try {
      const j = JSON.parse(out);
      if (j && typeof j === 'object' && !Array.isArray(j) && typeof j.text === 'string') return j.text;
    } catch { /* 非 JSON 响应按纯文本屏原样返回 */ }
    return out;
  } catch {
    return '';
  }
}

/** 默认副作用集：全部可经 deps 注入替换（测试不碰真实进程/终端）。 */
function buildDefaultDeps() {
  return {
    hc,
    hcGet,
    hcRead: defaultHcRead, // 092 R1-2 ①：只读读屏（生产 hc read 实屏；HC_BIN 置位的历史单测返回 ''）
    now: NOW_MS,
    sleep,
    pollMs: POLL_MS,
    ptySettleMs: null, // I-059：PTY 复位 settle 等待覆盖（默认见 defaultPtySettleMs；deps 注入优先）
    writePty: null, // I-059：自定义 PTY 直写实现（默认 /proc/<pid>/fd/1 + PTY 探测；单测经此实证复位序列）
    stopTimeoutMs: () => Number(process.env.ROTATE_STOP_TIMEOUT_MS) || 20_000,
    engineWaitMs: () => Number(process.env.ROTATE_ENGINE_WAIT_MS) || 25_000,
    readySettleMs: () => (process.env.ROTATE_READY_SETTLE_MS !== undefined ? Number(process.env.ROTATE_READY_SETTLE_MS) : 500),
    nullStatusWaitMs: () => (process.env.ROTATE_NULL_STATUS_WAIT_MS !== undefined ? Number(process.env.ROTATE_NULL_STATUS_WAIT_MS) : 4_000),
    newIdTimeoutMs: () => Number(process.env.ROTATE_NEWID_TIMEOUT_MS) || 120_000,
    forceWaitMs: () => Number(process.env.ROTATE_FORCE_WAIT_MS) || readRotateSettings().prepareTimeoutMin * 60_000,
    forceInputWaitMs: null, // I-152：--force 中断后等输入框出现/稳定的有界等待覆盖（默认见 resolveForceInputWaitMs）
    signalPid: defaultSignalPid,
    isPidAlive: (pid, procRoot) => isPidAlive(pid, procRoot ?? '/proc'),
    listEngineSessionIds: null, // I-086：跨引擎既有会话 ID 快照实现（默认走 engines.mjs 同名导出；单测可注入）
    nativeFileExists: null, // I-088：门禁②新会话盘上存在性（默认走 engines.mjs 同名导出；单测可注入）
    nativeProcessAlive: null, // I-088：门禁④老原生进程退出判定（默认走 engines.mjs 同名导出；单测可注入）
    deleteOldSession: null, // I-088：老原生会话删除实现（默认走 deleteOldNativeSessionViaPanel；单测可注入）
    cleanupPiArtifacts: null, // I-146：pi 老会话伴随目录与 subagent-artifacts 清理覆盖（默认走 cleanupPiSessionArtifacts）
    piHome: null,
    piSessionsDir: null,
    procRoot: null,
    stopEngine: null, // 完全自定义停旧实现（默认走 interrupt+signal 梯度）
    deliverInbox: null, // 自定义 .inbox 投递
    rollbackOldSession: null, // I-060：自定义回滚实现（默认 spawnSync 同目录 revive.mjs；显式 false 禁用回滚）
    notifyRollback: null, // I-060：回滚成功通知钩子（默认无操作，不得抛错阻塞）
    enableInPlaceNew: true, // 092 S5：生产默认优先尝试会话内 /new（HC_BIN / 显式 deps.inPlaceNew 可覆盖）
  };
}

/**
 * 优雅停旧前台进程退回常驻 shell（梯度对齐 agent-panel stop_foreground_agent_in_shell）：
 * hc interrupt → SIGTERM fgPid → 轮询回 shell（第 5 轮 ctrl+c、第 10 轮 SIGKILL）→ 超时失败。
 * 不换壳红线：终端主 shell pid（g.pid）任何情况下不得收停旧梯度信号（TERM/KILL）；前台 pid 回到终端主进程即视为已回壳
 * （argv 可能是正则不认识的自定义 shell 名，不再要求 argv 命中）。唯一例外 = I-059 resetShellPty：
 * 停旧完成后的复位窗口内对主 shell 只发 SIGINT（bash readline 丢弃脏行，交互 bash 不退出），永不 TERM/KILL。
 */
function stopOldForeground(deps, term, fgPid, termMainPid, onLog) {
  deps.hc(['interrupt', term], 15_000);
  if (fgPid && Number(fgPid) !== Number(termMainPid) && deps.isPidAlive(fgPid)) deps.signalPid(fgPid, 'SIGTERM');
  const deadline = deps.now() + deps.stopTimeoutMs();
  let round = 0;
  for (;;) {
    round++;
    const g = deps.hcGet(term);
    if (g.error) return { ok: false, reason: `终端失联（${g.error}）` };
    const fgIsMainShell = g.fgPid !== null && g.fgPid !== undefined && Number(g.fgPid) === Number(g.pid);
    const backToShell = fgIsMainShell || (isShellFg(g.fgArgv) && (g.fgPid === null || !deps.isPidAlive(g.fgPid)));
    if (backToShell) return { ok: true, rounds: round };
    if (round === 5) deps.hc(['keys', term, 'ctrl+c'], 5_000);
    if (round === 10 && g.fgPid && deps.isPidAlive(g.fgPid) && Number(g.fgPid) !== Number(g.pid)) {
      deps.signalPid(g.fgPid, 'SIGKILL');
      onLog('停旧升级 SIGKILL', `fgPid=${g.fgPid}`);
    }
    if (deps.now() >= deadline) return { ok: false, reason: `停旧超时（fg 仍未回 shell：${String(g.fgArgv).slice(0, 40)}）` };
    deps.sleep(deps.pollMs());
  }
}

/** 轮询捕获不同于旧 ID 的新原生 ID（argv 直提优先，回退 engines 按引擎反查）；
 *  I-086：excludeIds 非空时（跨引擎拉新前快照的目标引擎既有会话 ID 全集）命中即跳过继续轮询，
 *  只接受全新诞生的 ID，绝不误抓历史旧会话；
 *  I-141：轮询日志限频——起止各 1 条、按唯一 ID 去重跳过日志、可选 ≥30s 心跳（含轮询次数与耗时）。 */
export function captureNewNativeId(deps, term, engine, oldNativeId, cwd, onLog, excludeIds = null) {
  const startedAt = deps.now();
  const timeoutMs = deps.newIdTimeoutMs();
  const deadline = startedAt + timeoutMs;
  const heartbeatMs = 30_000;
  let lastHeartbeatAt = startedAt;
  let polls = 0;
  const seenSkippedIds = new Set();
  let lastHow = ''; // I-111：记住最后一次反查的 how，超时时随 reason 落 rotate.log（可诊断的 HOME/注册表路径）
  const limitLabel = timeoutMs >= 1000 ? `${Math.round(timeoutMs / 1000)}s` : `${timeoutMs}ms`;
  onLog('等待新原生 ID', `开始轮询（engine=${engine}，上限=${limitLabel}）`);
  for (;;) {
    polls++;
    const g = deps.hcGet(term);
    if (!g.error) {
      let id = extractIdFromArgv(engine, g.fgArgv);
      if (!id && (g.fgPid || g.pid)) {
        const look = lookupNativeIdByEngine(engine, { pid: g.fgPid, termPid: g.pid, cwd: g.cwd || cwd, fgArgv: g.fgArgv });
        lastHow = String(look?.how ?? '');
        id = look?.nativeId;
      }
      if (id && id !== '?' && id !== '—' && id !== oldNativeId && !excludeIds?.has(id)) {
        const elapsedMs = Math.max(0, deps.now() - startedAt);
        onLog('等待新原生 ID', `完成（polls=${polls}，elapsed=${elapsedMs}ms，id=${String(id).slice(0, 12)}…）`);
        return { ok: true, id };
      }
      if (id && excludeIds?.has(id) && !seenSkippedIds.has(id)) {
        seenSkippedIds.add(id);
        onLog('跳过目标引擎既有旧会话 ID', `${String(id).slice(0, 12)}…（I-086 跨引擎快照排除）`);
      }
    }
    const nowMs = deps.now();
    if (nowMs >= deadline) {
      const elapsedMs = Math.max(0, nowMs - startedAt);
      const reason = lastHow ? `捕获新原生 ID 超时（最后反查：${lastHow}）` : '捕获新原生 ID 超时';
      onLog('等待新原生 ID', `超时（polls=${polls}，elapsed=${elapsedMs}ms，reason=${reason}）`);
      return { ok: false, reason };
    }
    if (nowMs - lastHeartbeatAt >= heartbeatMs) {
      lastHeartbeatAt = nowMs;
      const elapsedMs = Math.max(0, nowMs - startedAt);
      onLog('等待新原生 ID', `轮询中（polls=${polls}，elapsed=${elapsedMs}ms）`);
    }
    deps.sleep(deps.pollMs());
  }
}

/** 等新引擎进程出现在前台（herdrNative 另等 status 就绪 idle/done + settle 再放行；customShell 如 zcode
 *  另等 screenRules.idle 输入提示符就绪再发首句，均防 TUI 启动期吞字）。失败返回携带 stage 区分两态
 *  （I-060）：'fg_not_started'=新引擎没起来仍卡空闲 shell（允许当场二次复位重试/保底回滚）；
 *  'status_not_ready'=已在前台运行仅 status 未就绪（保 I-052 语义：严禁重发命令、严禁回滚）。 */
function waitEngineForeground(deps, term, engine) {
  const spec = getEngineSpec(engine);
  const deadline = deps.now() + deps.engineWaitMs();
  for (;;) {
    const g = deps.hcGet(term);
    // I-065：argv 命中 matchArgv 或（herdrNative）status.app 命中 hcAgent/aliases 均视为已前台（缺陷②：
    // 运行态进程名 kimi-code 不再漏识别，杜绝空等到超时误判 fg_not_started 后向活 TUI 重发启动命令）
    if (isTargetEngineRunning(g, spec)) break;
    if (deps.now() >= deadline) {
      // I-065：超时分类——前台确为空闲 shell 才保留 fg_not_started（允许 I-060 当场二次重试/保底回滚）；
      // 前台被非 shell 进程/活 TUI 占据或 status 非空（有引擎态）一律 status_not_ready（I-052：严禁重发/回滚），
      // 绝不返回 fg_not_started。
      if (!isConfirmedIdleShell(g)) {
        return { ok: false, stage: 'status_not_ready', reason: `新引擎前台被非 shell 进程占据或 status 未就绪（${String(g.fgArgv ?? '').slice(0, 40)}）` };
      }
      return { ok: false, stage: 'fg_not_started', reason: `新引擎前台未就绪（${String(g.fgArgv ?? '').slice(0, 40)}）` };
    }
    deps.sleep(deps.pollMs());
  }
  // I-052：herdrNative 引擎 fgArgv 命中后继续等 status 就绪（idle/done + settle）再放行，
  // 防冷启动 TUI 吞接棒首句；status 为 null/undefined（刚拉起空会话/启动前 2–3s）走静默冷启动保护窗。
  if (spec?.kind === 'herdrNative') {
    const pollInterval = Math.max(1, deps.pollMs());
    // 终止性兜底：deps.now() 可被 ROTATE_NOW_MS 冻结（deadline 永不触发），轮询次数上限同步兜底
    const maxPolls = Math.max(1, Math.ceil(deps.engineWaitMs() / pollInterval));
    const explicitNullWait = process.env.ROTATE_NULL_STATUS_WAIT_MS !== undefined;
    // pollMs ≤ 50 视为测试注入：未显式设保护窗时 null 最多轮询 2 次即放行，绝不拖慢既有单测
    const nullPollCap = (!explicitNullWait && deps.pollMs() <= 50)
      ? 2
      : Math.max(1, Math.ceil(deps.nullStatusWaitMs() / pollInterval));
    let polls = 0;
    let nullPolls = 0;
    for (;;) {
      const g = deps.hcGet(term);
      polls++;
      const raw = typeof g.status === 'string' ? g.status : (g.status && typeof g.status === 'object' ? g.status.state : null);
      const status = typeof raw === 'string' ? raw.trim().toLowerCase() : '';
      if (status === 'idle' || status === 'done') {
        deps.sleep(deps.readySettleMs ? deps.readySettleMs() : 500);
        return { ok: true };
      }
      if (status === '') {
        nullPolls++;
        if (nullPolls >= nullPollCap) return { ok: true }; // 保护窗耗尽仍无 status：放行
      }
      if (polls >= maxPolls || deps.now() >= deadline) {
        return { ok: false, stage: 'status_not_ready', reason: `新引擎 status 未就绪（${status || 'null'}）` };
      }
      deps.sleep(deps.pollMs());
    }
  }
  const idlePattern = spec?.screenRules?.idle;
  if (idlePattern) {
    const idleRe = new RegExp(idlePattern, 'i');
    const tailLines = Number(spec.screenRules.tailLines) || 35;
    for (;;) {
      const r = deps.hc(['read', term, '--json'], 5_000);
      if (r.error || r.status !== 0) break; // mock hc 或不可读：温和放行
      try {
        const j = JSON.parse(r.out);
        const raw = typeof j.text === 'string' ? j.text : (Array.isArray(j.lines) ? j.lines.join('\n') : '');
        const tail = stripAnsi(raw).split('\n').slice(-tailLines).join('\n');
        if (idleRe.test(tail)) break;
      } catch { break; }
      if (deps.now() >= deadline) break;
      deps.sleep(deps.pollMs());
    }
  }
  return { ok: true };
}

/**
 * I-124：解析接棒首句里 `--complete` 应调用的 rotate.mjs 路径：
 *   - M 模式：优先项目根 `<root>/scripts/rotate.mjs`（存在即用），否则回退自身路径；
 *   - S 模式：优先显式覆盖（opts.toolboxRotate / CODINGHUB_TOOLBOX_ROTATE / CODINGHUB_DEPLOY_SCRIPTS_DIR /
 *     CODINGHUB_PREFIX=<prefix>/share/codinghub/scripts/rotate.mjs）→ XDG_DATA_HOME 或 ~/.local/share/
 *     codinghub/scripts/rotate.mjs（存在即用）→ 回退自身路径（含 --in-place 部署）。
 */
export function resolveStarterRotatePath(root, mode = null, opts = {}) {
  const selfPath = opts.selfPath || fileURLToPath(import.meta.url);
  const existsFn = typeof opts.exists === 'function' ? opts.exists : existsSync;
  const env = opts.env ?? process.env;
  let resolvedMode = String(mode ?? '').trim().toUpperCase();
  if (!resolvedMode && root) {
    try { resolvedMode = String(parseRoster(root, { defaultMode: 'M' }).mode || 'M').toUpperCase(); } catch { resolvedMode = 'M'; }
  }
  if (!resolvedMode) resolvedMode = 'M';
  if (resolvedMode === 'M') {
    if (root) {
      const projRotate = join(String(root), 'scripts', 'rotate.mjs');
      if (existsFn(projRotate)) return projRotate;
    }
    return selfPath;
  }
  if (typeof opts.toolboxRotate === 'string' && opts.toolboxRotate.trim()) {
    return opts.toolboxRotate.trim();
  }
  const explicitRotate = String(env.CODINGHUB_TOOLBOX_ROTATE || '').trim();
  if (explicitRotate && existsFn(explicitRotate)) return explicitRotate;
  const deployScriptsDir = String(env.CODINGHUB_DEPLOY_SCRIPTS_DIR || '').trim();
  if (deployScriptsDir) {
    const cand = join(deployScriptsDir, 'rotate.mjs');
    if (existsFn(cand)) return cand;
  }
  const prefix = String(env.CODINGHUB_PREFIX || '').trim();
  if (prefix) {
    const cand = join(prefix, 'share', 'codinghub', 'scripts', 'rotate.mjs');
    if (existsFn(cand)) return cand;
  }
  const homeDir = opts.homeDir || String(env.HOME || '').trim() || osHomedir();
  const dataHome = String(env.XDG_DATA_HOME || '').trim() || join(homeDir, '.local', 'share');
  const deployed = join(dataHome, 'codinghub', 'scripts', 'rotate.mjs');
  if (existsFn(deployed)) return deployed;
  return selfPath;
}

/** 接棒首句（指明读取三件套、核对 Git 漂移、大字喊话、执行 --complete）。 */
export function buildFirstSentence(role, root, oldId8, hardFallback, transcriptFile, opts = {}) {
  // I-124：S 模式指向该项目实际使用的工具箱部署路径；M 模式优先项目自身 <root>/scripts/rotate.mjs。
  const rotatePath = shellSingleQuote(opts.rotateScriptPath || resolveStarterRotatePath(root, opts.mode ?? null, opts));
  const rootQ = shellSingleQuote(root);
  const lines = [
    `[会话新生] 你刚经历会话新生（原会话 ${oldId8} 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：`,
    `1. 读取 AGENTS.md 与 ledger/tasks.md（含当前任务指针）；`,
    `2. 读取 work/handoffs/${role}/LATEST.md（YAML 头含 Git 漂移锚点，请用 git status/diff 核对现状是否漂移）；`,
    `3. 向对话窗输出大字喊话：# ✅ 会话新生完成，已接棒就绪；`,
    `4. 执行 node ${rotatePath} ${role} --project-root ${rootQ} --complete 完成解标与信箱冲刷。`,
  ];
  if (hardFallback) {
    lines.splice(1, 0, `0. 上一班未产出主观交接（硬兜底）：先读 work/handoffs/${role}/archive/${transcriptFile ?? ''} 清洗稿，把 LATEST.md 主观段落补写完整；`);
  }
  return lines.join('\n');
}

/**
 * I-060 保底回滚默认实现：spawnSync 同目录 revive.mjs 复活原会话（严禁静态 import 防循环依赖）。
 * env 透传 process.env：契约原文的 cleanHostEnv 辅助在仓内不存在（stage 045 supervisor 已裁决），
 * 生产需要 PATH/HOME、测试依赖 HC_BIN 透传给 revive 子进程。 */
function defaultRollbackViaRevive({ root, role }) {
  const revivePath = join(dirname(fileURLToPath(import.meta.url)), 'revive.mjs');
  const r = spawnSync(process.execPath, [revivePath, role, '--project-root', root], { env: process.env, timeout: 60_000, encoding: 'utf8' });
  if (r.status === 0) return { ok: true };
  return { ok: false, reason: (r.stderr || r.stdout || '').slice(0, 160) };
}

// ===== 阶段 092 S5：会话内 /new 重生（AT8 / I-210） =====
// 边界：重生侧只把「/new 等原始命令」交给邮局投递服务（deliverWithUnifiedLock）；邮局不关心内容，
// 也不懂重生语义。四类回退（通道失败 / 新 id 超时 / TUI 无响应 / CLI 升级等）一律无缝退回既有
// 「退出再启动」完整路径，零破坏 042 / 079 / 083 / 092-i216 行为。

function coerceNativeId(value) {
  const raw = value && typeof value === 'object'
    ? (value.nativeId ?? value.newNativeId ?? value.id ?? value.sessionId ?? '')
    : value;
  return typeof raw === 'string' ? raw.trim() : '';
}

function isUsableNativeId(value, oldNativeId = null) {
  const id = coerceNativeId(value);
  if (!id || id === '?' || id === '—') return null;
  if (oldNativeId && id === oldNativeId) return null;
  return id;
}

/** 读 /proc/<pid>/stat 的 starttime（字段 22），按 /proc/stat btime 与 CLK_TCK 折算毫秒。 */
function readProcStartMs(procRoot, pid) {
  try {
    const statText = readFileSync(join(procRoot, String(pid), 'stat'), 'utf8');
    const idx = statText.lastIndexOf(')');
    if (idx < 0) return null;
    const rest = statText.slice(idx + 1).trim().split(/\s+/);
    const startTicks = Number(rest[19]);
    if (!Number.isFinite(startTicks)) return null;
    let btime = null;
    try {
      const m = /^btime\s+(\d+)\s*$/m.exec(readFileSync(join(procRoot, 'stat'), 'utf8'));
      if (m) btime = Number(m[1]);
    } catch { /* 无 /proc/stat：退回 pid 目录时间 */ }
    if (!Number.isFinite(btime)) {
      try { return statSync(join(procRoot, String(pid))).mtimeMs; } catch { return null; }
    }
    const clkTck = Number(process.env.CLK_TCK) > 0 ? Number(process.env.CLK_TCK) : 100;
    return btime * 1000 + (startTicks * 1000) / clkTck;
  } catch {
    try { return statSync(join(procRoot, String(pid))).mtimeMs; } catch { return null; }
  }
}

/**
 * 只读探测 CLI 是否已在旧进程启动后被升级：/proc/<pid>/exe 为 "(deleted)"，或 exe 文件 mtime
 * 晚于进程启动时间（安装器原地替换二进制）。永不抛错；无 /proc 信息一律 false（不误杀 /new）。
 * 第三参兼容 procRoot 字符串或 { procRoot, baselineMtimeMs/exeMtimeMs }（单测注入基线）。
 */
export function detectCliUpgraded(engine, fgPid, procRoot = '/proc') {
  try {
    let pidArg = fgPid;
    let root = procRoot;
    let baseline = null;
    if (pidArg && typeof pidArg === 'object') {
      const o = pidArg;
      pidArg = o.fgPid ?? o.pid;
      root = o.procRoot ?? root;
      baseline = o.baselineMtimeMs ?? o.exeMtimeMs ?? o.mtimeMs ?? null;
    }
    const pid = Number(pidArg);
    if (!Number.isInteger(pid) || pid <= 0) return false;
    const base = String(root || '/proc');
    const exeLink = join(base, String(pid), 'exe');
    let target = null;
    try { target = readlinkSync(exeLink); } catch { target = null; }
    if (target && /\(deleted\)/i.test(target)) return true;
    const exePath = target ? target.replace(/\s+\(deleted\)$/i, '') : exeLink;
    let exeStat = null;
    try { exeStat = statSync(exePath); } catch { return false; }
    if (baseline !== null && baseline !== undefined && Number.isFinite(Number(baseline))) {
      return Math.abs(Number(exeStat.mtimeMs) - Number(baseline)) > 1000;
    }
    const startMs = readProcStartMs(base, pid);
    if (startMs === null) return false;
    return Number(exeStat.mtimeMs) > startMs + 1000;
  } catch {
    return false;
  }
}

/**
 * 纯函数：判定当前会话能否原地 `/new` 重生（不投递、不动进程）。
 * 任一前置/回退条件不满足即 { eligible:false, reason }；全通过返回投递参数与按引擎活配置读取的新 id 元数据。
 */
export function evaluateInPlaceNewEligibility(engine, opts = {}) {
  const rotateSpec = opts.rotateSpec ?? getRotateSpec(engine);
  const command = typeof rotateSpec?.newSessionCommand === 'string' ? rotateSpec.newSessionCommand.trim() : '';
  if (!rotateSpec || rotateSpec.supportsInPlaceNew !== true || !command) {
    return { eligible: false, reason: 'unsupported_engine' };
  }
  const targetEngine = opts.targetEngine ?? opts.engine ?? null;
  if (targetEngine && targetEngine !== engine) return { eligible: false, reason: 'engine_changed' };
  if (opts.cwdChanged === true) return { eligible: false, reason: 'cwd_changed' };
  if (opts.injectChanged === true) return { eligible: false, reason: 'inject_changed' };
  if (opts.cliUpgraded === true) return { eligible: false, reason: 'cli_upgraded' };
  if (opts.tuiResponsive === false) return { eligible: false, reason: 'tui_unresponsive' };
  if (opts.forceRelaunch === true) return { eligible: false, reason: 'relaunch_requested' };
  if (opts.modelOrEffortChanged === true) return { eligible: false, reason: 'model_effort_changed' };
  return {
    eligible: true,
    command,
    postNewCommandTemplate: typeof rotateSpec.postNewCommandTemplate === 'string' ? rotateSpec.postNewCommandTemplate : '',
    newIdSource: typeof rotateSpec.newIdSource === 'string' ? rotateSpec.newIdSource : '',
    newIdScreenRegex: typeof rotateSpec.newIdScreenRegex === 'string' ? rotateSpec.newIdScreenRegex : '',
  };
}

/** 读屏结果归一：支持 string / {text} / {lines} / hc read --json 的 {out}；统一剥 ANSI。 */
function normalizeScreenText(value) {
  if (value == null) return '';
  if (typeof value === 'string') return stripAnsi(value);
  if (Array.isArray(value)) return stripAnsi(value.join('\n'));
  if (typeof value === 'object') {
    if (typeof value.text === 'string') return stripAnsi(value.text);
    if (Array.isArray(value.lines)) return stripAnsi(value.lines.join('\n'));
    if (typeof value.out === 'string') {
      try { return normalizeScreenText(JSON.parse(value.out)); } catch { return stripAnsi(value.out); }
    }
  }
  return '';
}

/** 默认读屏：opts.readScreenFn/readScreen/screenText 注入优先；否则 hc read --json（无 term 时零副作用空串）。 */
function defaultReadScreenText(opts = {}) {
  const injected = opts.readScreenFn ?? opts.readScreen;
  if (typeof injected === 'function') {
    try { return normalizeScreenText(injected(opts)); } catch { return ''; }
  }
  if (typeof opts.screenText === 'string') return normalizeScreenText(opts.screenText);
  const term = opts.term ?? opts.hcTerm;
  if (!term) return '';
  try {
    const read = typeof opts.hc === 'function' ? opts.hc : hc;
    const r = read(['read', term, '--json'], 8_000);
    if (r && !r.error && (!Number.isInteger(r.status) || r.status === 0)) return normalizeScreenText(r.out);
  } catch { /* 读屏失败：交由回退路径 */ }
  return '';
}

/** 屏显正则提取第 1 捕获组；多处命中取最后一个可用 id（过滤旧 id），避免旧屏残留误判。 */
function matchScreenNativeId(pattern, screenText, oldNativeId) {
  if (!pattern) return null;
  let re;
  try { re = new RegExp(pattern, 'g'); } catch { return null; }
  let hit = null;
  for (let m = re.exec(screenText); m; m = re.exec(screenText)) {
    const id = isUsableNativeId(m[1], oldNativeId);
    if (id) hit = id;
    if (m[0] === '') re.lastIndex++;
  }
  if (hit) return hit;
  try {
    const m = new RegExp(pattern).exec(screenText);
    return m ? isUsableNativeId(m[1], oldNativeId) : null;
  } catch {
    return null;
  }
}

/** codex /status 屏显兜底：Session ID / Conversation ID / Thread ID 后跟 UUID 形 id。 */
function matchStatusScreenNativeId(screenText, oldNativeId) {
  const patterns = [
    /(?:session|conversation|thread)\s*id\s*[:：]?\s*([0-9a-fA-F][0-9a-fA-F-]{7,})/gi,
    /(?:session|conversation|thread)\s*id\s*[:：]?\s*([A-Za-z0-9][A-Za-z0-9._:-]{5,})/gi,
  ];
  for (const re of patterns) {
    let hit = null;
    for (let m = re.exec(screenText); m; m = re.exec(screenText)) {
      const id = isUsableNativeId(m[1], oldNativeId);
      if (id) hit = id;
      if (m[0] === '') re.lastIndex++;
    }
    if (hit) return hit;
  }
  return null;
}

/** 候选会话 id 的存储 mtime（measureSessionStorage 只读定位；失败按 0 排后）。 */
function sessionIdMtimeMs(engine, nativeId, opts) {
  try {
    const storage = measureSessionStorage(engine, {
      nativeId,
      cwd: opts.cwd,
      fgPid: opts.fgPid,
      termPid: opts.termPid,
      home: opts.home,
      procRoot: opts.procRoot,
    });
    const file = storage?.jsonlPath || storage?.dbPath;
    if (!file) return 0;
    return statSync(file).mtimeMs;
  } catch {
    return 0;
  }
}

/** 按引擎反查最新原生 id（区别于 oldNativeId）：pid/latest lookup 优先，再枚举既有会话按存储 mtime 降序。 */
function pickLatestEngineNativeId(engine, opts = {}, oldNativeId = null) {
  const lookupFn = opts.lookupNativeIdFn;
  const lookupCtx = {
    pid: opts.pid ?? opts.fgPid,
    fgPid: opts.fgPid,
    termPid: opts.termPid,
    cwd: opts.cwd,
    fgArgv: opts.fgArgv,
    home: opts.home,
    procRoot: opts.procRoot,
  };
  if (typeof lookupFn === 'function') {
    try {
      const hit = isUsableNativeId(lookupFn(engine, lookupCtx), oldNativeId);
      if (hit) return hit;
    } catch { /* 注入失败走默认 */ }
  }
  try {
    const hit = isUsableNativeId(lookupNativeIdByEngine(engine, lookupCtx)?.nativeId, oldNativeId);
    if (hit) return hit;
  } catch { /* 反查失败走快照 */ }
  let ids = null;
  try {
    const listFn = opts.listEngineSessionIdsFn ?? opts.listEngineSessionIds ?? listEngineSessionIds;
    ids = listFn(engine, {
      pid: opts.termPid ?? opts.pid,
      fgPid: opts.fgPid,
      termPid: opts.termPid,
      cwd: opts.cwd,
      fgArgv: opts.fgArgv,
      home: opts.home,
      procRoot: opts.procRoot,
    });
  } catch {
    ids = null;
  }
  const excluded = opts.excludeIds instanceof Set
    ? opts.excludeIds
    : new Set(Array.isArray(opts.excludeIds) ? opts.excludeIds : []);
  const candidates = [...(ids ?? [])]
    .map((id) => isUsableNativeId(id, oldNativeId))
    .filter((id) => id && !excluded.has(id));
  if (candidates.length === 0) return null;
  if (candidates.length === 1) return candidates[0];
  return candidates
    .map((id) => ({ id, mtime: sessionIdMtimeMs(engine, id, opts) }))
    .sort((a, b) => b.mtime - a.mtime)[0]?.id ?? null;
}

/**
 * 按 `[engine.rotate].newIdSource` 读取 /new 之后的新原生会话 id（过滤 oldNativeId）：
 *   - transcript_latest / conversations_latest / session_jsonl_latest：lookup / 会话快照取最新；
 *   - rollout_or_status：最新 rollout 优先，其次读屏匹配 /status 的 Session ID；
 *   - screen_regex：读屏后按 newIdScreenRegex 第 1 捕获组提取（如 kimi）。
 * 所有外部读取均可注入（lookupNewIdFn / readScreenFn / listEngineSessionIdsFn），任何异常降级 null。
 */
export function extractNewSessionIdAfterInPlaceNew(engine, opts = {}) {
  const rotateSpec = opts.rotateSpec ?? getRotateSpec(engine);
  const oldNativeId = coerceNativeId(opts.oldNativeId ?? opts.oldId) || null;
  const accept = (value) => isUsableNativeId(value, oldNativeId);
  const injected = opts.lookupNewIdFn ?? opts.lookupNewId;
  if (typeof injected === 'function') {
    let result;
    try { result = injected(); } catch { result = null; }
    if (result && typeof result.then === 'function') return result.then((v) => accept(v), () => null);
    const hit = accept(result);
    if (hit) return hit;
  }
  const source = typeof rotateSpec?.newIdSource === 'string' ? rotateSpec.newIdSource : '';
  const hasInjectedLookup = typeof injected === 'function';
  const screenText = () => defaultReadScreenText(opts);
  if (source === 'screen_regex') {
    const pattern = opts.newIdScreenRegex ?? rotateSpec?.newIdScreenRegex ?? '';
    return matchScreenNativeId(pattern, screenText(), oldNativeId);
  }
  if (source === 'transcript_latest' || source === 'conversations_latest' || source === 'session_jsonl_latest') {
    // 注入 lookup 时由调用方掌控轮询序列：返回旧 id 就继续等，绝不回落到真实会话存储误抓历史会话。
    if (hasInjectedLookup) return null;
    return pickLatestEngineNativeId(engine, opts, oldNativeId);
  }
  if (source === 'rollout_or_status') {
    if (hasInjectedLookup) return matchStatusScreenNativeId(screenText(), oldNativeId);
    const fromStore = pickLatestEngineNativeId(engine, opts, oldNativeId);
    if (fromStore) return fromStore;
    return matchStatusScreenNativeId(screenText(), oldNativeId);
  }
  // 未知/未配置 source：不猜，交回退路径。
  return null;
}

/**
 * 总台注册表（~/.config/codinghub/projects.json）同步默认实现：仅当项目已在册时刷新登记条目，
 * 不在册不擅自注册（重生不是项目登记入口）。返回 { ok, entry?, skipped? }，永不抛错。
 * I-218：入口先 fail-closed 校验 root（字符串 / 非空 / 绝对路径 / 无 `[object ` 片段），
 * 非法一律 { ok:false, reason:'invalid_project_root' }，绝不把对象转成 `[object Object]` 写进注册表。
 */
function defaultSyncProjectRegistry(root, patch) {
  patch = patch && typeof patch === 'object' ? patch : {};
  if (typeof root !== 'string' || root.trim() === '' || !isAbsolute(root.trim()) || root.includes('[object ')) {
    return { ok: false, reason: 'invalid_project_root' };
  }
  const safeRoot = root.trim();
  try {
    const abs = resolve(safeRoot);
    const registered = readRegistry().projects.some((p) => resolve(p.dir) === abs);
    if (!registered) return { ok: true, skipped: 'not_registered' };
    const mode = patch.mode === 'S' || patch.mode === 'M' ? patch.mode : null;
    const entry = registerProject(safeRoot, { mode });
    return { ok: true, entry };
  } catch (err) {
    return { ok: false, reason: String(err?.message ?? err).slice(0, 200) };
  }
}

/**
 * 注入回调签名自适应：无参/单参按对象调用，多参按 (root, role, patch) 调用（默认 updateRosterMember 为 4 参）。
 */
function callRosterUpdate(fn, { root, role, patch, onLog }) {
  if (fn.length <= 1) return fn({ root, role, ...patch });
  return fn(root, role, patch, onLog);
}

/**
 * 注入回调签名自适应：
 * - 单参回调接收 `{ root, ...patch }` 对象（绝不把该对象直接交给 registerProject(dir)——I-218 防 `[object Object]`）；
 * - 双参回调接收 `(root, patch)`；多参回调接收 `(root, role, patch, newNativeId)`。
 * 默认实现 defaultSyncProjectRegistry 另行处理 (root, patch)。
 */
function callRegistryUpdate(fn, { root, patch, newNativeId }) {
  if (fn === defaultSyncProjectRegistry) return fn(root, patch);
  if (fn.length <= 1) return fn({ root, ...patch });
  if (fn.length === 2) return fn(root, patch);
  return fn(root, patch.role, patch, newNativeId);
}

/** 把注入校验器返回值归一为 { model, effort }（字符串 / 对象 / 其他）。 */
function coerceVerifiedRuntime(value, engine = '') {
  if (typeof value === 'string') {
    const model = value.trim();
    return { model: model || null, effort: null };
  }
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const model = typeof value.model === 'string' && value.model.trim() ? value.model.trim() : null;
    const effortRaw = typeof value.effort === 'string' && value.effort.trim() ? value.effort.trim() : null;
    return { model, effort: validateEngineEffort(engine, effortRaw) };
  }
  return { model: null, effort: null };
}

/** 新会话 rollout 路径（opts.newJsonlPath 可为字符串或 (newNativeId) => path）。 */
function resolveNewJsonlPath(source, newNativeId) {
  try {
    if (typeof source === 'function') {
      const value = source(newNativeId);
      return typeof value === 'string' && value.trim() ? value.trim() : null;
    }
    if (typeof source === 'string' && source.trim()) return source.trim();
  } catch { /* 注入解析失败：跳过 rollout */ }
  return null;
}

/**
 * R1-2 ①：读取 /new 之后的实际运行时 { model, effort }。
 * 优先级：注入 opts.verifyModelFn > 新会话 rollout（opts.newJsonlPath）> 轮询实屏（读屏结果缓存 / hc read，
 * 最多 modelCheckTimeoutMs=4000ms 等状态行刷新）。任何异常降级 null 字段，绝不抛错。
 * requireEffort（阶段 093 S2）：引擎声明 rotate.effortObservable=true 且本路径无补投档位命令时，
 * 档位与模型同等对待——读不出档位就继续轮询直到超时，绝不把「没读到」当成「没变」。
 */
async function readNewSessionRuntime({
  engine, opts, newNativeId, expectedModel, expectedEffort, requireEffort = false, sleepFn, nowFn,
}) {
  const out = { model: null, effort: null };
  const needsMore = () => !out.model || (requireEffort === true && !out.effort);
  const apply = (value) => {
    const v = coerceVerifiedRuntime(value, engine);
    if (!out.model && v.model) out.model = v.model;
    if (!out.effort && v.effort) out.effort = v.effort;
  };
  if (typeof opts.verifyModelFn === 'function') {
    try {
      const value = await Promise.resolve(opts.verifyModelFn({
        engine, newNativeId, expectedModel, expectedEffort, opts,
      }));
      apply(value);
    } catch { /* 注入校验失败：继续 rollout / 屏幕 */ }
  }
  if (needsMore()) {
    const rolloutPath = resolveNewJsonlPath(opts.newJsonlPath, newNativeId);
    if (rolloutPath) {
      try {
        const fromRollout = extractSessionRuntimeConfig(engine, {
          jsonlPath: rolloutPath,
          ...(opts.home ? { home: opts.home } : {}),
          ...(opts.configDir ? { configDir: opts.configDir } : {}),
          readSettings: false,
          explicitModel: null,
          explicitEffort: null,
        });
        apply(fromRollout);
      } catch { /* rollout 不可读：继续屏幕 */ }
    }
  }
  if (needsMore()) {
    const timeoutRaw = Number(opts.modelCheckTimeoutMs);
    const timeoutMs = Number.isFinite(timeoutRaw) && timeoutRaw >= 0 ? timeoutRaw : 4_000;
    const pollRaw = Number(opts.modelCheckPollMs);
    const pollMs = Number.isFinite(pollRaw) && pollRaw >= 0 ? pollRaw : 200;
    const deadline = nowFn() + timeoutMs;
    for (let attempt = 0; attempt < 1_000; attempt += 1) {
      let screenText = '';
      try { screenText = defaultReadScreenText(opts) || ''; } catch { screenText = ''; }
      if (screenText) apply(extractScreenModelEffort(engine, screenText));
      if (!needsMore() || pollMs <= 0 || nowFn() >= deadline) break;
      await Promise.resolve(sleepFn(pollMs));
    }
  }
  return out;
}

/**
 * 执行会话内 `/new` 重生（AT8）：邮局 raw-command 投递 → pi 等补投档位 → 轮询新 id →
 * 回写 roster 与总台注册表。任何一步失败返回 { ok:false, fallback:true, reason }，调用方必须
 * 无缝回退既有「退出再启动」路径（绝不半途停旧 / 绝不丢交接）。
 * 全部依赖可注入（deliverFn / readScreenFn / lookupNewIdFn / updateRosterFn / updateRegistryFn /
 * sleepFn / pollTimeoutMs / pollIntervalMs / verifyModelFn / modelCheckTimeoutMs），缺省接真实实现。
 */
export async function executeInPlaceNewRotate(opts = {}) {
  const {
    root, role, engine, term, oldNativeId = null, effort = null, member = null,
    courierCtx = null, mailSpec = null, onLog = () => {},
  } = opts;
  const rotateSpec = opts.rotateSpec ?? getRotateSpec(engine);
  // C263：切会话前时刻——早于任何 postNewCommand/切后通知；外部显式 beforeMs 优先（测试/回滚重入）。
  const switchStartMs = Number(opts.beforeMs) > 0 ? Number(opts.beforeMs) : Date.now();
  const eligibility = evaluateInPlaceNewEligibility(engine, {
    ...opts,
    rotateSpec,
    targetEngine: opts.targetEngine,
  });
  if (!eligibility.eligible) return { ok: false, fallback: true, reason: eligibility.reason };
  const command = eligibility.command;
  const payloadFor = (text) => ({ text, kind: 'raw-command', noPrefix: true, keysOnly: true, submit: true });
  // I-086 同源快照：默认读会话存储时先冻结既有 id 全集，轮询只接受 /new 之后全新诞生的 id，
  // 绝不把别的历史会话误当新会话；注入式单测由调用方自行掌控 fixture，不做隐式快照。
  let preExistingIds = null;
  const storeSource = new Set(['transcript_latest', 'conversations_latest', 'session_jsonl_latest', 'rollout_or_status'])
    .has(eligibility.newIdSource);
  const hasInjectedLookup = typeof opts.lookupNewIdFn === 'function' || typeof opts.lookupNewId === 'function';
  const hasInjectedList = typeof opts.listEngineSessionIdsFn === 'function' || typeof opts.listEngineSessionIds === 'function';
  if (opts.excludeIds instanceof Set) preExistingIds = opts.excludeIds;
  else if (Array.isArray(opts.excludeIds)) preExistingIds = new Set(opts.excludeIds);
  else if (storeSource && !hasInjectedLookup && !hasInjectedList) {
    try {
      const snap = listEngineSessionIds(engine, {
        pid: opts.termPid ?? opts.fgPid ?? opts.pid,
        fgPid: opts.fgPid,
        termPid: opts.termPid,
        cwd: opts.cwd,
        fgArgv: opts.fgArgv,
        home: opts.home,
        procRoot: opts.procRoot,
      });
      preExistingIds = snap instanceof Set ? snap : new Set(snap ?? []);
    } catch { preExistingIds = null; }
  }
  const deliverFn = typeof opts.deliverFn === 'function'
    ? opts.deliverFn
    : (ctx, targetMember, payload, deliveryOpts) => deliverWithUnifiedLock(ctx, targetMember, payload, deliveryOpts);
  const deliver = async (text) => {
    try {
      return await deliverFn(courierCtx, member, payloadFor(text), { mailSpec });
    } catch (err) {
      return { outcome: 'failed', reason: String(err?.code ?? err?.message ?? err).slice(0, 120) || 'deliver_failed' };
    }
  };
  const inPlaceNowFn = typeof opts.nowFn === 'function' ? opts.nowFn : Date.now;
  const inPlaceSleepFn = typeof opts.sleepFn === 'function' ? opts.sleepFn : sleep;
  // R1-2 ①：发送 /new 之前确定期望运行时（重生前真实模型/档位）。
  // 优先 opts.expectedModel / opts.expectedEffort；否则用实屏 + 会话记录 + 设置文件只读提取。
  const explicitExpectedModel = typeof opts.expectedModel === 'string' && opts.expectedModel.trim()
    ? opts.expectedModel.trim()
    : null;
  const explicitExpectedEffort = typeof opts.expectedEffort === 'string' && opts.expectedEffort.trim()
    ? opts.expectedEffort.trim()
    : null;
  const runtimeContext = Boolean(opts.jsonlPath || opts.fgArgv || opts.configDir || opts.home);
  const providedScreen = typeof opts.readScreenFn === 'function' || typeof opts.readScreen === 'function';
  let expectedModel = explicitExpectedModel;
  let expectedEffort = explicitExpectedEffort;
  if (!expectedModel && !expectedEffort && (runtimeContext || providedScreen)) {
    let preScreenText = '';
    try { preScreenText = defaultReadScreenText(opts) || ''; } catch { preScreenText = ''; }
    if (runtimeContext) {
      const preRuntime = extractSessionRuntimeConfig(engine, {
        ...(preScreenText ? { screenText: preScreenText } : {}),
        ...(opts.jsonlPath ? { jsonlPath: opts.jsonlPath } : {}),
        ...(opts.fgArgv ? { fgArgv: opts.fgArgv } : {}),
        ...(opts.fgPid ? { fgPid: opts.fgPid } : {}),
        ...(opts.configDir ? { configDir: opts.configDir } : {}),
        ...(opts.home ? { home: opts.home } : {}),
        ...(oldNativeId ? { sessionId: oldNativeId } : {}),
        readSettings: true,
        explicitModel: null,
        explicitEffort: null,
      });
      expectedModel = preRuntime.model;
      expectedEffort = preRuntime.effort;
    } else if (preScreenText) {
      const fromScreen = extractScreenModelEffort(engine, preScreenText);
      expectedModel = fromScreen.model;
      expectedEffort = fromScreen.effort;
    }
  }
  const first = await deliver(command);
  if (first?.outcome !== 'queued') {
    return { ok: false, fallback: true, reason: first?.reason || 'deliver_failed' };
  }
  let postCommand = '';
  let postCommandSent = false;
  const template = typeof eligibility.postNewCommandTemplate === 'string' ? eligibility.postNewCommandTemplate : '';
  if (template.trim()) {
    const validEffort = validateEngineEffort(engine, effort);
    if (validEffort) {
      postCommand = template.split('{effort}').join(validEffort);
      const postRes = await deliver(postCommand);
      if (postRes?.outcome !== 'queued') {
        return { ok: false, fallback: true, reason: 'post_new_command_failed' };
      }
      postCommandSent = true;
    }
  }

  const timeoutRaw = Number(opts.pollTimeoutMs);
  const timeoutMs = Number.isFinite(timeoutRaw) && timeoutRaw >= 0
    ? timeoutRaw
    : (Number(process.env.ROTATE_NEWID_TIMEOUT_MS) || 120_000);
  const intervalRaw = Number(opts.pollIntervalMs);
  const intervalMs = Number.isFinite(intervalRaw) && intervalRaw >= 0
    ? intervalRaw
    : (Number(process.env.ROTATE_POLL_MS) || 400);
  const nowFn = typeof opts.nowFn === 'function' ? opts.nowFn : Date.now;
  const sleepFn = typeof opts.sleepFn === 'function' ? opts.sleepFn : sleep;
  const deadline = nowFn() + timeoutMs;
  const extractOpts = {
    ...opts,
    rotateSpec,
    oldNativeId,
    term,
    engine,
    ...(preExistingIds ? { excludeIds: preExistingIds } : {}),
  };
  let newNativeId = null;
  for (;;) {
    try {
      const found = await Promise.resolve(extractNewSessionIdAfterInPlaceNew(engine, extractOpts));
      newNativeId = isUsableNativeId(found, oldNativeId);
    } catch {
      newNativeId = null;
    }
    if (newNativeId) break;
    if (nowFn() >= deadline) return { ok: false, fallback: true, reason: 'new_id_timeout' };
    if (intervalMs > 0) await Promise.resolve(sleepFn(intervalMs));
  }

  // R1-2 ①：/new 之后、回写 roster 与总台注册表之前核对实际运行时。
  // 一旦观测到 actualModel 与期望不符（TUI「仅本会话」切换到启动默认）立即失败回退，绝不半途回写。
  // 阶段 093 S2（C255 方案 B）：expectedModel 非空 ⇒ 必须读出 actual.model，读不出即回退；
  // actual.effort 只对 rotate.effortObservable=true 的引擎强核（本路径无补投档位命令时），其余引擎仅在
  // 读出且不匹配时回退。expectedModel 为空且无注入 verifyModelFn 时维持原行为（不做任何核对、直接放行）。
  const effortObservable = rotateSpec?.effortObservable === true;
  const requireEffort = Boolean(effortObservable && expectedEffort && !template.trim());
  if (expectedModel || typeof opts.verifyModelFn === 'function' || requireEffort) {
    const actual = await readNewSessionRuntime({
      engine,
      opts,
      newNativeId,
      expectedModel,
      expectedEffort,
      requireEffort,
      sleepFn: inPlaceSleepFn,
      nowFn: inPlaceNowFn,
    });
    const expectedKey = normalizeModelCompareKey(expectedModel);
    const actualKey = normalizeModelCompareKey(actual.model);
    const expectedEffortKey = normalizeModelCompareKey(expectedEffort);
    const actualEffortKey = normalizeModelCompareKey(actual.effort);
    // 有期望模型却读不出新会话模型：判失败（绝不把「没读到」当作「没变」），不回写 roster / 注册表。
    if (expectedKey && !actualKey) {
      return {
        ok: false,
        fallback: true,
        reason: 'model_unverified_after_new',
        expectedModel: expectedKey,
        actualModel: null,
        expectedEffort: expectedEffortKey || null,
        actualEffort: actualEffortKey || null,
        newNativeId,
      };
    }
    const modelReverted = Boolean(expectedKey && actualKey && expectedKey !== actualKey);
    const effortReverted = Boolean(
      expectedEffortKey
      && actualEffortKey
      && expectedEffortKey !== actualEffortKey
      && !postCommandSent
      && !template.trim()
    );
    if (modelReverted || effortReverted) {
      return {
        ok: false,
        fallback: true,
        reason: 'model_reverted_after_new',
        expectedModel: expectedKey || null,
        actualModel: actualKey || null,
        expectedEffort: expectedEffortKey || null,
        actualEffort: actualEffortKey || null,
        newNativeId,
      };
    }
    // 引擎声明档位可稳定观测（rotate.effortObservable=true）：有期望档位却读不出，同样判失败。
    if (effortObservable && expectedEffortKey && !actualEffortKey && !postCommandSent && !template.trim()) {
      return {
        ok: false,
        fallback: true,
        reason: 'effort_unverified_after_new',
        expectedModel: expectedKey || null,
        actualModel: actualKey || null,
        expectedEffort: expectedEffortKey,
        actualEffort: null,
        newNativeId,
      };
    }
  }

  const rosterPatch = { nativeId: newNativeId };
  const rosterFn = typeof opts.updateRosterFn === 'function' ? opts.updateRosterFn : updateRosterMember;
  let rosterRes = null;
  try {
    rosterRes = await Promise.resolve(callRosterUpdate(rosterFn, { root, role, patch: rosterPatch, onLog }));
  } catch (err) {
    rosterRes = { ok: false, error: String(err?.message ?? err) };
  }
  if (rosterRes && rosterRes.ok === false) {
    onLog('in_place_new roster 回写失败', rosterRes.error || 'unknown');
  }
  // 阶段 098：会话内 /new 重生收尾同步刷新 `## 席位环境`（避免保留旧 nativeId 导致重启兜底拒用）。
  syncSeatEnvAfterRotate({ root, role, engine, newNativeId, term, crossEngine: false, deps: opts, onLog });
  const registryPatch = {
    role,
    engine,
    mode: member?.mode ?? null,
    oldNativeId,
    nativeId: newNativeId,
    newNativeId,
    nativeSessionId: newNativeId,
  };
  const registryFn = typeof opts.updateRegistryFn === 'function' ? opts.updateRegistryFn : defaultSyncProjectRegistry;
  let registryRes = null;
  try {
    registryRes = await Promise.resolve(callRegistryUpdate(registryFn, { root, patch: registryPatch, newNativeId }));
  } catch (err) {
    registryRes = { ok: false, error: String(err?.message ?? err) };
  }
  if (registryRes && registryRes.ok === false) {
    onLog('in_place_new 总台注册表同步失败', registryRes.error || registryRes.reason || 'unknown');
  }
  // T420 / C258 裁决 2-1：新会话 ID 已捕获并核对通过（roster 已回写）——旧会话的通知身份全部作废：
  // 作废旧会话的写交接指令信、清掉其余已通知未读信的 notifiedAt，让新会话重新收到「你有新信」。
  // 邮局不可用绝不阻断重生（后续首句投递自带重试）。
  try {
    resetSeatNotificationsOnSessionChange(root, role, { oldNativeId, newNativeId, beforeMs: switchStartMs });
  } catch { /* 通知重置失败不阻断重生 */ }
  return {
    ok: true,
    method: 'in_place_new',
    newNativeId,
    postCommandSent,
  };
}

/**
 * 手术主体：质检通过的 .pending-handoff.md + 旧会话上下文 → 原壳换新原生 ID。
 * 时序（契约）：锁切 switching → 采集 Git/清洗归档/拼装落盘（绝不动进程）→ 删草稿 → 停旧 →
 * 清草稿 → 隔离脚本（剥参不改名）/宿主默认命令拉新 → 等前台 → 发首句 → 捕获新 ID →
 * 回写 roster 第 4 列 / run-session.sh / hc 标签 / LATEST YAML → 锁切 awaiting_new。
 * fullAccess：roster.full_access 透传（S2 做法 2），仅影响非隔离实例的宿主默认启动命令模板档位。
 * target：{ engine?, model?, effort? } 显式覆写（优先于 lock.target）。双模式（阶段 042 · I-029）：
 *   - 按原 Agent 重生（未给 target.engine）：保留原 run-session.sh 全部 export 与隔离标签（零修改环境变量与
 *     隔离目录）；agy 无实例脚本时按 codinghub.agy_home 标签重建鉴权环境（A6）；未显式指定 model/effort 时经
 *     extractSessionRuntimeConfig 只读继承原会话运行时配置，剥离旧模型/思考参后按 buildModelEffortArgs 注入新参启动；
 *   - 换指定 Agent 重生（target.engine 明确给出，含等于原引擎——I-123）：按面板当前默认配置拉起；agy 目标即使
 *     与原引擎相同也不沿用旧终端 codinghub.agy_home 标签（判据是「显式指定了目标引擎」，不是「引擎是否变」）；
 *     target.engine ≠ origEngine 时校验 getEngineSpec 存在并忽略旧隔离壳直接 freshLaunchCommand(targetEngine)；
 *     按 targetEngine 捕获新 ID；引擎真变时 updateRosterEngineAndNativeId 原子回写 roster 第 2 & 4 列；
 *     清旧 4 个 agent_panel.* 隔离标签后设新 agent/session_id；LATEST YAML 头记 engine: <targetEngine>
 *     与 previous_engine: <origEngine>。
 * 任何进程级失败返回 { ok:false, exitCode:7 }（锁留 switching 交 watchdog 死锁检测）。
 */
export async function execSurgery({ root, member, lock, hardFallback, fullAccess = true, deps, onLog, target, mode = null, roster = null }) {
  assertWritableRoot(root, 'rotate.execSurgery');
  // C263：停旧前时刻——旧通知身份/旧会话作用域信件的唯一过期基准，绝不使用切后时间。
  const switchStartMs = Date.now();
  const role = member.role;
  let parsedRoster = roster ?? deps?.roster ?? null;
  if (!parsedRoster && root && existsSync(join(root, 'ledger', 'roster.md'))) {
    try { parsedRoster = parseRoster(root, { defaultMode: 'M' }); } catch { parsedRoster = null; }
  }
  const resolvedMode = mode ?? parsedRoster?.mode ?? 'M';
  const disableNative = hasEnabledSubcliForMember(parsedRoster, member?.name || role);
  const starterRotatePath = resolveStarterRotatePath(root, resolvedMode);
  const term = lock.hcTerm || member.hcTerm;
  const engine = member.engine || lock.engine || 'claude';
  const oldNativeId = lock.oldNativeId || null;
  const priorNativeId = oldNativeId;
  const oldId8 = sessionId8(oldNativeId);
  // —— 目标解析（任何落盘/停旧之前：换指定 Agent 先校验引擎存在，fail-fast 不留半成品归档）——
  const lockTarget = lock && typeof lock.target === 'object' && lock.target ? lock.target : {};
  const targetSpec = { ...lockTarget, ...(target && typeof target === 'object' ? target : {}) };
  const crossEngine = Boolean(targetSpec.engine && targetSpec.engine !== engine);
  const launchEngine = crossEngine ? targetSpec.engine : engine;
  const targetEngine = launchEngine; // 语义别名：校验/构造一律按最终目标引擎
  // 080 S5（I-123）：显式「换指定 Agent 重生」（面板/CLI 给了目标引擎，即使等于原引擎）按面板当前默认
  // 配置拉起，不沿用旧终端 codinghub.agy_home 标签；「按原 Agent 重生」（未给目标引擎）与复活仍用标签。
  const explicitAgentChoice = Boolean(targetSpec.engine);
  if (crossEngine && !getEngineSpec(launchEngine)) {
    onLog('未知目标引擎', String(launchEngine));
    return { ok: false, exitCode: 7, reason: `未知目标引擎: ${launchEngine}` };
  }
  // 锁记手术进程 pid：死锁检测（isRoleRotating）按本进程死活判 switching/awaiting_new 悬挂
  writeRotateLock(root, role, { phase: 'switching', phaseStartedAt: deps.now(), pid: process.pid });

  // —— 先落盘全部文件（Git 漂移锚点 → 体积探测 → 清洗稿 → INDEX 行 → 快照 → LATEST）——
  const g0 = deps.hcGet(term);
  // I-086：跨引擎拉新前、停旧之前先快照目标引擎既有会话 ID 全集（captureNewNativeId 据此只接受全新诞生的 ID）
  const preExistingIds = crossEngine
    ? (deps.listEngineSessionIds ?? listEngineSessionIds)(launchEngine, { cwd: g0.cwd || root, pid: g0.pid })
    : null;
  const git = collectGitInfo(root);
  // 阶段 092 R1-1：先确定旧会话 HOME（用于 transcript 兜底与模型/档位读取）。
  const agyLabelHome = engine === 'agy'
    && typeof g0.labels?.['codinghub.agy_home'] === 'string'
    && g0.labels['codinghub.agy_home'].trim()
    ? expandTilde(g0.labels['codinghub.agy_home'].trim())
    : null;
  const procHome = g0.fgPid ? readProcEnvVar(g0.fgPid, 'HOME') : null;
  const runtimeHome = procHome || agyLabelHome || undefined;
  const storage = safeMeasureStorage(engine, {
    nativeId: oldNativeId,
    cwd: g0.cwd || member.home || root,
    fgPid: g0.fgPid,
    termPid: g0.pid,
    fgArgv: g0.fgArgv,
  });
  let jsonlPath = storage?.jsonlPath ?? null;
  if (!jsonlPath) jsonlPath = resolveSessionTranscriptPath(engine, oldNativeId, { home: runtimeHome ?? null });
  // 模型/思考等级：显式 target 优先；按原 Agent 重生时经 extractSessionRuntimeConfig 只读继承。
  // 092 S5（I-209）：完整上下文交给读取器——优先级严格为 显式指定 > 会话记录 > 设置文件 > 启动命令行；
  // 档位一律先过 validateEngineEffort，非法档位绝不进命令行。currentRuntime 另留一份用于 /new 回退判定。
  let extraArgs = [];
  let currentRuntime = { model: null, effort: null };
  let startupRuntime = { model: null, effort: null };
  let modelOrEffortChanged = false;
  let runtimeHomeForRotate = null;
  {
    runtimeHomeForRotate = runtimeHome ?? null;
    // R1-2 ①：deps.hcRead 可用时只读采集当前屏文本（TUI /model 切换后未发新轮次也能看到实模型）。
    let preScreenText = '';
    if (typeof deps?.hcRead === 'function') {
      try {
        const rawScreen = deps.hcRead(term);
        preScreenText = typeof rawScreen === 'string'
          ? rawScreen
          : String(rawScreen?.out ?? rawScreen?.text ?? '');
      } catch { preScreenText = ''; }
    }
    const runtimeCtx = {
      fgArgv: g0.fgArgv,
      fgPid: g0.fgPid,
      jsonlPath,
      sessionId: oldNativeId,
      ...(runtimeHome ? { home: runtimeHome } : {}),
      ...(preScreenText ? { screenText: preScreenText } : {}),
      readSettings: true,
    };
    let runtime = { model: null, effort: null };
    if (!crossEngine) {
      runtime = extractSessionRuntimeConfig(engine, {
        ...runtimeCtx,
        explicitModel: targetSpec.model || null,
        explicitEffort: targetSpec.effort || null,
      });
      currentRuntime = (targetSpec.model || targetSpec.effort)
        ? extractSessionRuntimeConfig(engine, { ...runtimeCtx, explicitModel: null, explicitEffort: null })
        : runtime;
      // 启动默认配置（不含实屏与旧会话记录）：用于识别 TUI「仅本会话」切换后 /new 会被回退。
      startupRuntime = extractSessionRuntimeConfig(engine, {
        fgArgv: g0.fgArgv,
        fgPid: g0.fgPid,
        ...(runtimeHome ? { home: runtimeHome } : {}),
        readSettings: true,
        explicitModel: null,
        explicitEffort: null,
      });
    }
    let model = targetSpec.model || runtime.model || null;
    let effort = targetSpec.effort || runtime.effort || null;
    if (effort) {
      const validated = validateEngineEffort(targetEngine, effort);
      if (!validated && targetSpec.effort) onLog('非法思考等级已丢弃', `${launchEngine} ${String(effort).slice(0, 40)}`);
      effort = validated;
    }
    if (!crossEngine) {
      const targetEffort = targetSpec.effort ? validateEngineEffort(targetEngine, targetSpec.effort) : null;
      // R1-2 ①：会话内模型/档位与启动默认不同（含 Codex TUI 内「仅本会话」切换）→ 不走 /new，
      // 直接回退「退出再启动」并携带 currentRuntime 的 --model / model_reasoning_effort。
      const currentModelKey = normalizeModelCompareKey(currentRuntime.model);
      const startupModelKey = normalizeModelCompareKey(startupRuntime.model);
      const currentEffortKey = normalizeModelCompareKey(currentRuntime.effort);
      const startupEffortKey = normalizeModelCompareKey(startupRuntime.effort);
      modelOrEffortChanged = Boolean(
        (targetSpec.model && targetSpec.model !== currentRuntime.model)
        || (targetSpec.effort && targetEffort !== currentRuntime.effort)
        || (currentModelKey !== startupModelKey)
        || (currentEffortKey !== startupEffortKey)
      );
    }
    extraArgs = buildModelEffortArgs(launchEngine, { model, effort });
    if (extraArgs.length) onLog('模型/思考等级注入', `${launchEngine} ${extraArgs.map(shellSingleQuote).join(' ')}`);
  }
  const handoffDir = ensureHandoffDirs(root, role);
  const stamp = archiveStamp(new Date(deps.now()));
  const iso = new Date(deps.now()).toISOString();
  const transcriptFile = `${stamp}-${oldId8}-transcript.md`;
  const handoffFile = `${stamp}-${oldId8}-handoff.md`;

  let cleaned = null;
  try { cleaned = cleanTranscriptToMarkdown(engine, jsonlPath); } catch { cleaned = null; }
  if (cleaned === null) onLog('清洗稿跳过', jsonlPath ? `清洗失败或无可用行：${jsonlPath}` : '未定位到旧 transcript JSONL');
  else atomicWriteText(join(handoffDir, 'archive', transcriptFile), cleaned);

  const subjective = hardFallback ? '' : (() => {
    try { return readFileSync(pendingHandoffPath(root, role), 'utf8'); } catch { return ''; }
  })();

  const assembleOpts = {
    ts: stamp,
    iso,
    role,
    engine: launchEngine,
    previousEngine: crossEngine ? engine : '',
    mode: lock.mode ?? 'auto',
    rosterMode: resolvedMode,
    rotateScriptPath: starterRotatePath,
    oldSessionId: oldNativeId ?? '',
    newSessionId: '',
    jsonlPath: jsonlPath ?? '',
    storage,
    git,
    subjective,
    hardFallback,
    handoffDir,
    archiveDir: join(handoffDir, 'archive'),
    handoffFile,
    transcriptFile: cleaned === null ? null : transcriptFile,
  };
  // 归档快照 = 不限量全量封存（含完整主观正文；不可变）
  atomicWriteText(join(handoffDir, 'archive', handoffFile), assembleHandoffMarkdown({ ...assembleOpts, maxBytes: Number.MAX_SAFE_INTEGER }));
  // I-030：归档时同步追加 archive/INDEX.md 单行（engine 列记被归档旧会话的原引擎，与 id8 同指一班次）
  try {
    appendArchiveIndexRow(handoffDir, {
      ts: stamp,
      id8: oldId8,
      engine,
      gitHead: git.head ?? '',
      topic: firstTopicSentence(subjective),
      handoffFile,
    });
  } catch { /* 索引失败不阻塞手术 */ }
  // LATEST = 16 KiB 预算内活体入口（超长截主观正文并指路快照），tmp+rename 原子替换
  atomicWriteText(join(handoffDir, 'LATEST.md'), assembleHandoffMarkdown(assembleOpts));

  // —— 接棒首句（079 S7：入邮局 system 信经投递员投递，claude 走 socket/PTY 暂存保障；留局补投）——
  const firstSentence = buildFirstSentence(role, root, oldId8, hardFallback, cleaned === null ? null : transcriptFile, { mode: resolvedMode, rotateScriptPath: starterRotatePath });
  const deliverAndVerifyFirstSentence = async () => {
    const firstSentStartMs = Date.now();
    // 测试/嵌入注入缝：deps.deliverSystemNowPreferServer 优先；旧旗标 deps.deliverSystem 继续兼容。
    const deliverFirstSentence = typeof deps?.deliverSystemNowPreferServer === 'function'
      ? deps.deliverSystemNowPreferServer
      : (typeof deps?.deliverSystem === 'function'
        ? (rootArg, roleArg, text, opts) => deps.deliverSystem(buildRotateMailCtx(rootArg, deps), roleArg, text, opts)
        : deliverSystemNowPreferServer);
    const firstSent = await deliverFirstSentence(root, role, firstSentence, { awaitMs: MAIL_AWAIT_MS(), from: 'rotate', engine: launchEngine, term, deps, urgent: true });
    if (!firstSent.ok) onLog('接棒首句未即时投递', `信件 ${firstSent.id ?? '?'} 留局（${firstSent.dead ?? 'courier_hold'}），投递员将补投`);

    // D3 / C154 二.1：先确认接棒首句已送达，再抓新原生 ID；dead / 超时一律按未送达处理。
    const firstLetter = firstSent?.id ? readMail(root, role, String(firstSent.id)) : null;
    let firstSentenceDelivered = isFirstSentenceDelivered(firstLetter, firstSent, firstSentStartMs);
    let firstSentenceDetail = firstLetter?.deadReason || firstLetter?.holdReason || firstLetter?.state || firstSent?.reason || 'timeout';
    if (!firstSentenceDelivered && firstLetter?.state === 'dead') {
      firstSentenceDetail = firstLetter.deadReason || 'dead';
    } else if (!firstSentenceDelivered && !firstLetter && firstSent?.ok === true) {
      // 旧单测/嵌入 mock 只返回 { ok:true, id } 但未落盘信件：按即时送达兼容，不破坏旧流程。
      firstSentenceDelivered = true;
    } else if (!firstSentenceDelivered) {
      const waited = await waitFirstSentenceDelivered({ root, role, letterId: firstSent?.id ? String(firstSent.id) : null, firstSent, firstSentStartMs, deps });
      firstSentenceDelivered = waited.ok;
      firstSentenceDetail = waited.ok ? null : waited.detail;
    }
    if (!firstSentenceDelivered) {
      // 兼容既有 HC_BIN 假 hc 单测（无真实投递链、也未显式声明等待）：旧流程只看留局日志后继续抓 ID。
      // 一旦 deps.firstSentenceWaitMs / ROTATE_FIRST_SENTENCE_WAIT_MS 显式给值，则严格按 D3 失败返回。
      const waitExplicit = deps?.firstSentenceWaitMs != null || process.env.ROTATE_FIRST_SENTENCE_WAIT_MS !== undefined;
      if (process.env.HC_BIN && !waitExplicit) {
        onLog('接棒首句未送达（HC_BIN 测试隔离兼容）', `${firstSentenceDetail}；继续抓新原生 ID`);
      } else {
        const reason = `first_sentence_undelivered:${firstSentenceDetail}；${adoptHint(role)}`;
        onLog('接棒首句未送达', reason);
        return { ok: false, reason };
      }
    }
    return { ok: true };
  };

  // —— 092 S5（I-210 / AT8）：同引擎优先尝试会话内 /new 重生；失败无缝回退退出再启动 ——
  const inPlaceSetting = deps?.inPlaceNew;
  const inPlaceEnabled = inPlaceSetting === true
    || (inPlaceSetting && typeof inPlaceSetting === 'object')
    || (deps?.enableInPlaceNew === true && !process.env.HC_BIN);
  if (inPlaceEnabled && !crossEngine) {
    const settings = inPlaceSetting && typeof inPlaceSetting === 'object' ? inPlaceSetting : {};
    const eligibility = evaluateInPlaceNewEligibility(engine, {
      targetEngine: launchEngine,
      cwdChanged: settings.cwdChanged === true,
      injectChanged: settings.injectChanged === true,
      cliUpgraded: typeof settings.cliUpgraded === 'boolean'
        ? settings.cliUpgraded
        : detectCliUpgraded(engine, g0.fgPid, deps?.procRoot ?? settings.procRoot),
      tuiResponsive: settings.tuiResponsive,
      forceRelaunch: lock.mode === 'force' || settings.forceRelaunch === true,
      modelOrEffortChanged,
      rotateSpec: settings.rotateSpec,
      ...(settings.eligibility && typeof settings.eligibility === 'object' ? settings.eligibility : {}),
    });
    if (eligibility.eligible) {
      const inPlace = await executeInPlaceNewRotate({
        root,
        role,
        engine,
        term,
        oldNativeId,
        effort: targetSpec.effort || currentRuntime.effort,
        expectedModel: currentRuntime.model || null,
        expectedEffort: currentRuntime.effort || null,
        jsonlPath,
        ...(runtimeHomeForRotate ? { home: runtimeHomeForRotate } : {}),
        // R1-2 ①：新会话 rollout 只读定位（模型回退核对用，失败降级屏幕轮询）。
        newJsonlPath: (nativeId) => {
          try {
            const next = measureSessionStorage(launchEngine, {
              nativeId,
              cwd: g0.cwd || root,
              fgPid: g0.fgPid,
              termPid: g0.pid,
              ...(runtimeHomeForRotate ? { home: runtimeHomeForRotate } : {}),
            });
            return next?.jsonlPath ?? null;
          } catch { return null; }
        },
        member,
        pid: g0.fgPid,
        fgPid: g0.fgPid,
        termPid: g0.pid,
        cwd: g0.cwd || root,
        fgArgv: g0.fgArgv,
        courierCtx: buildRotateMailCtx(root, deps),
        mailSpec: settings.mailSpec,
        deliverFn: settings.deliverFn,
        readScreenFn: settings.readScreenFn,
        lookupNewIdFn: settings.lookupNewIdFn,
        updateRosterFn: settings.updateRosterFn,
        updateRegistryFn: settings.updateRegistryFn,
        sleepFn: settings.sleepFn,
        pollTimeoutMs: settings.pollTimeoutMs,
        pollIntervalMs: settings.pollIntervalMs,
        rotateSpec: settings.rotateSpec,
        onLog,
      });
      if (inPlace.ok) {
        appendRotateLog(root, role, 'in_place_new_ok', `engine=${engine} ${sessionId8(oldNativeId)} → ${sessionId8(inPlace.newNativeId)}${inPlace.postCommandSent ? '；已补投档位' : ''}`);
        onLog('会话内 /new 重生成功', `${engine} ${String(oldNativeId ?? '').slice(0, 12)}… → ${String(inPlace.newNativeId).slice(0, 12)}…`);
        const firstVerify = await deliverAndVerifyFirstSentence();
        if (!firstVerify.ok) return { ok: false, exitCode: 7, reason: firstVerify.reason };
        const isoInPlace = resolveInstanceScript(g0.labels, g0.fgArgv, g0.argv);
        return finalizeCapturedSession({
          root, role, term, engine, launchEngine, crossEngine: false, explicitAgentChoice: false,
          iso1: isoInPlace, extraArgs, handoffDir, oldId8, newId: inPlace.newNativeId,
          deps, onLog, disableNativeSubagents: disableNative,
        });
      }
      appendRotateLog(root, role, 'in_place_new_fallback', `${engine}: ${inPlace.reason || 'unknown'}`);
      onLog('会话内 /new 回退退出再启动', String(inPlace.reason || 'unknown'));
    } else {
      appendRotateLog(root, role, 'in_place_new_fallback', `${engine}: ${eligibility.reason}`);
    }
  }

  // —— 停旧 → 清草稿 → 起新 ——
  const stop = deps.stopEngine
    ? deps.stopEngine(term, g0.fgPid)
    : stopOldForeground(deps, term, g0.fgPid, g0.pid, onLog);
  if (!stop.ok) {
    onLog('停旧失败', stop.reason);
    return { ok: false, exitCode: 7, reason: stop.reason };
  }
  // T420 / C258 / C263 / C265：旧会话已停、新会话即将拉起——旧会话的通知身份全部作废（含发给旧会话的
  // 会话作用域信件）；其余已通知未读信只清停旧前（switchStartMs）的旧通知身份，切后首句绝不被误清。静默失败。
  try {
    if (root && role) resetSeatNotificationsOnSessionChange(root, role, { oldNativeId: priorNativeId, newNativeId: null, beforeMs: switchStartMs });
  } catch { /* 通知重置失败不阻断手术 */ }
  // I-159：停旧成功回壳后立即复位一次——即便后续因缺启动命令/二次门禁等原因提前返回，
  // 也不把脏鼠标/键盘模式留在常驻 shell（resetShellPty 幂等，不会阻止随后 launchAndWait 再复位）。
  const g1 = deps.hcGet(term);
  resetShellPty(g0?.pid ?? g1?.pid, deps);
  // 换指定 Agent 重生：忽略旧隔离壳（旧 run-session.sh 是原引擎的，不重写不重跑），直接走宿主 freshLaunchCommand
  const iso1 = crossEngine ? null : resolveInstanceScript(g1.labels, g1.fgArgv, g1.argv);
  if (iso1) {
    // 隔离实例：先剥参重写 run-session.sh（目录名不变、env 行零触碰），命令拼装交给纯函数。
    const rw = rewriteRunSessionScript(engine, iso1.scriptPath, null, extraArgs, { disableNativeSubagents: disableNative });
    if (!rw.ok) {
      onLog('隔离脚本剥参失败', rw.reason);
      return { ok: false, exitCode: 7, reason: rw.reason };
    }
  }
  // 092 S8：非隔离宿主启动统一注入邮局通道（隔离脚本路径 / 测试假 HC_BIN 环境一律跳过；
  // 显式 deps.mailInject 优先，便于单测冻结外部注入结果）。任何注入失败只降级记录，绝不阻断重生。
  let mailInject = deps?.mailInject !== undefined ? deps.mailInject : null;
  if (deps?.mailInject === undefined && !iso1 && !process.env.HC_BIN && deps?.enableMailInject !== false) {
    try {
      mailInject = await assembleMailChannelInject(launchEngine, 'rotate', {
        seatKey: role,
        projectRoot: root,
        cwd: g0.cwd || root,
      });
      const written = materializeMailInjectFiles(mailInject?.files, g0.cwd || root);
      if (written.length > 0) onLog('邮局注入文件落盘', `${written.length} 个：${written.join(', ')}`);
    } catch (err) {
      onLog('邮局通道注入失败（降级继续）', String(err?.message ?? err).slice(0, 200));
      mailInject = null;
    }
  }
  const built = buildRelaunchCommand({
    engine,
    launchEngine,
    crossEngine,
    explicitAgentChoice,
    iso1,
    fgArgv: g0.fgArgv,
    labels: g1.labels ?? {},
    fullAccess,
    disableNative,
    extraArgs,
    mailInject,
  });
  if (!built.ok) {
    onLog('无可用全新启动命令', `引擎 ${launchEngine} 无 fgArgv 且无 resumeCmd 模板`);
    return { ok: false, exitCode: 7, reason: built.reason };
  }
  const launchCmd = built.cmd;
  // I-059/I-060/I-090：launchAndWait = hcGet 终端 → resetShellPty 彻底复位（I-059）→ clearTerminalDraft
  // 发 hc keys ctrl+c 秒破 herdr-core draft_wait=60s 草稿锁（shell 模式；shellPid:null 不重复复位）→
  // 发启动命令（75s > draft_wait 60s）→ 等前台。
  const launchAndWait = () => {
    const gCur = deps.hcGet(term);
    resetShellPty(gCur?.pid, deps);
    clearTerminalDraft(term, { mode: 'shell', shellPid: null, deps });
    return deps.hc(['send', term, wrapShellResetCommand(` ${launchCmd}`)], PTY_SEND_TIMEOUT_MS);
  };
  // 092 S5（AT8 / C239）：omp 的 --model 会回写用户 config.yml 默认模型；启动前快照，等新进程就绪
  // （含二次重试与提前返回路径）后原子还原。try/finally 保证任何分支都不把用户默认模型改脏。
  const rotateForConfig = getRotateSpec(launchEngine);
  const preserveConfigYml = rotateForConfig?.preserveConfigYml === true;
  const specForGuard = getEngineSpec(launchEngine);
  const modelFlagForGuard = specForGuard?.modelFlag ? String(specForGuard.modelFlag).trim() : '';
  const escapedModelFlag = modelFlagForGuard.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const hasModelArg = Boolean(modelFlagForGuard) && (
    extraArgs.some((arg) => String(arg) === modelFlagForGuard || String(arg).startsWith(`${modelFlagForGuard}=`))
    || new RegExp(`(?:^|\\s)${escapedModelFlag}(?:\\s|=|$)`).test(String(launchCmd))
  );
  let ompSnapshot = null;
  const restoreConfigSnapshot = () => {
    if (!ompSnapshot) return;
    const snap = ompSnapshot;
    ompSnapshot = null;
    try {
      const restore = typeof deps?.restoreOmpConfigSnapshot === 'function'
        ? deps.restoreOmpConfigSnapshot
        : restoreOmpConfigSnapshot;
      const res = restore(snap);
      if (res && res.ok === false) onLog('omp config.yml 还原失败', String(res.error ?? res.reason ?? 'unknown').slice(0, 160));
      else if (res?.changed) onLog('omp config.yml 已还原', '用户默认模型未被 --model 改写');
    } catch (err) {
      onLog('omp config.yml 还原异常', String(err?.message ?? err).slice(0, 160));
    }
  };
  if (preserveConfigYml && hasModelArg) {
    try {
      const capture = typeof deps?.captureOmpConfigSnapshot === 'function'
        ? deps.captureOmpConfigSnapshot
        : captureOmpConfigSnapshot;
      ompSnapshot = capture({
        home: deps?.ompConfigHome ?? effectiveHostHome(),
        ...(deps?.ompConfigPath ? { configPath: deps.ompConfigPath } : {}),
      });
      if (ompSnapshot?.error) onLog('omp config.yml 快照失败', String(ompSnapshot.error).slice(0, 160));
    } catch (err) {
      ompSnapshot = null;
      onLog('omp config.yml 快照异常', String(err?.message ?? err).slice(0, 160));
    }
  }
  let fgReady;
  try {
    const sent = launchAndWait();
    // I-090：首发失败不再直接 fail-fast（旧病灶：腿在空 bash 晾死）——流入既有 I-060 二次复位重试与
    // 保底回滚（回滚仅在 oldNativeId && deps.rollbackOldSession !== false 时执行）；终端失联类硬故障
    // 由后续 hcGet/isConfirmedIdleShell 门禁兜住，不会向活 TUI 灌命令。
    if (sent.status !== 0) {
      onLog('首次发送启动命令失败，转入二次复位重试与回滚保护', String(sent.err || sent.out).slice(0, 120));
      fgReady = { ok: false, stage: 'fg_not_started', reason: '向原壳发送启动命令失败' };
    } else {
      fgReady = waitEngineForeground(deps, term, launchEngine);
    }
    if (!fgReady.ok && fgReady.stage === 'fg_not_started') {
      // I-060 自救：仅 fg_not_started（新引擎没起来、仍卡空闲 shell）当场二次 PTY 复位 + 重发重试 1 次；
      // I-065 硬门禁：重发前必须确证空闲 shell（无错 + status==null + 前台即主 shell pid 或 shell argv），
      // 绝不向活 TUI/异种前台进程粘贴启动命令，非空闲 shell 一律按 status_not_ready 失败（锁留 switching）。
      onLog('新引擎首次拉起失败，执行二次 PTY 复位重试', fgReady.reason);
      const gRetry = deps.hcGet(term);
      let retryReason = fgReady.reason;
      if (gRetry.error) retryReason = `${fgReady.reason}（二次重试前终端不可读：${gRetry.error}）`;
      if (!isConfirmedIdleShell(gRetry)) {
        onLog('终端非空闲 shell，禁止重发启动命令', retryReason);
        return { ok: false, exitCode: 7, reason: `status_not_ready：二次重试前终端非空闲 shell，禁止重发启动命令（${retryReason}）` };
      }
      const sent2 = launchAndWait();
      if (sent2.status !== 0) {
        fgReady = { ok: false, stage: 'fg_not_started', reason: retryReason };
      } else {
        const fgRetry = waitEngineForeground(deps, term, launchEngine);
        if (!fgRetry.ok && fgRetry.stage === 'status_not_ready') {
          // I-052 语义保住：新引擎已在活 TUI 前台，严禁重发命令/回滚，锁留 switching 交 watchdog
          onLog('新引擎前台未就绪', fgRetry.reason);
          return { ok: false, exitCode: 7, reason: fgRetry.reason };
        }
        fgReady = fgRetry;
      }
    }
  } finally {
    restoreConfigSnapshot();
  }
  if (!fgReady.ok) {
    if (fgReady.stage === 'fg_not_started' && oldNativeId && deps.rollbackOldSession !== false) {
      // I-065/I-060 保底回滚安全前置：revive.mjs 复活前必须确证已退回空闲 shell——若前台仍被异种
      // 非目标进程占据，revive 会误判「已在线 no-op」假成功。先用既有停旧梯度（deps.stopEngine 或
      // stopOldForeground，与手术开头停旧同一分支）退壳（stopOldForeground 自带有界轮询等待），
      // 超时失败则如实 onLog 并放弃回滚（锁转 blocked 交 D-014，绝不带异种前台强行回滚）。
      const gBeforeRb = deps.hcGet(term);
      if (!gBeforeRb.error && !isConfirmedIdleShell(gBeforeRb)) {
        onLog('回滚前前台仍有非 shell 进程，先停旧退回空闲 shell', String(gBeforeRb.fgArgv ?? '').slice(0, 40));
        const stopBack = deps.stopEngine
          ? deps.stopEngine(term, gBeforeRb.fgPid)
          : stopOldForeground(deps, term, gBeforeRb.fgPid, gBeforeRb.pid, onLog);
        if (!stopBack.ok) {
          onLog('回滚前停旧超时，放弃自动回滚', stopBack.reason);
          writeRotateLock(root, role, { phase: 'switching', blocked: true, phaseStartedAt: deps.now(), pid: process.pid });
          setHcLifecycle(term, 'rotating_blocked');
          return { ok: false, exitCode: 7, rolledBack: false, reason: `${fgReady.reason}；回滚前停旧失败：${stopBack.reason}` };
        }
        // I-159：回滚前停旧成功回壳后立即复位，防脏模式残留（后续回滚失败提前返回也不漏）。
        resetShellPty(gBeforeRb?.pid, deps);
      }
      // C154 二.3 ②：隔离实例拉新前已剥掉旧会话 id，回滚前必须先写回；否则 revive.mjs 直接执行这份
      // 剥过参的脚本会起出空白新会话、roster 却仍记旧 id。写回失败绝不删锁/绝不回滚（锁转 blocked）。
      if (iso1) {
        let rwBack;
        try {
          rwBack = rewriteRunSessionScript(engine, iso1.scriptPath, oldNativeId, extraArgs, { disableNativeSubagents: disableNative });
        } catch (e) {
          rwBack = { ok: false, reason: e?.message ?? String(e) };
        }
        if (!rwBack.ok) {
          onLog('回滚前隔离脚本写回旧会话 id 失败，放弃自动回滚', rwBack.reason);
          writeRotateLock(root, role, { phase: 'switching', blocked: true, phaseStartedAt: deps.now(), pid: process.pid });
          setHcLifecycle(term, 'rotating_blocked');
          return { ok: false, exitCode: 7, rolledBack: false, reason: `${fgReady.reason}；回滚前隔离脚本写回失败：${rwBack.reason}` };
        }
        onLog('回滚前隔离脚本已恢复旧会话 id', `${engine} ${String(oldNativeId).slice(0, 12)}…`);
      }
      // I-060 保底回滚：保留 LATEST.md 与 archive/，清 .rotate.lock 与 codinghub.lifecycle= 后自动复活原会话
      deleteRotateLock(root, role);
      setHcLifecycle(term, null);
      const rb = typeof deps.rollbackOldSession === 'function'
        ? deps.rollbackOldSession({ root, role, term, oldEngine: engine, oldNativeId, targetEngine: launchEngine, reason: fgReady.reason })
        : defaultRollbackViaRevive({ root, role });
      if (rb?.ok) {
        onLog('新引擎拉起失败，已自动回滚复活原会话', `${role} 原引擎 ${engine}（${String(fgReady.reason).slice(0, 100)}）`);
        if (typeof deps.notifyRollback === 'function') {
          try { deps.notifyRollback({ root, role, term, oldEngine: engine, oldNativeId, targetEngine: launchEngine, reason: fgReady.reason }); } catch { /* 通知失败不阻塞 */ }
        }
        return { ok: false, exitCode: 7, rolledBack: true, reason: `${fgReady.reason}（已自动回滚复活原会话 ${engine}）` };
      }
      writeRotateLock(root, role, { phase: 'switching', blocked: true, phaseStartedAt: deps.now(), pid: process.pid });
      setHcLifecycle(term, 'rotating_blocked');
      return { ok: false, exitCode: 7, rolledBack: false, reason: `${fgReady.reason}；自动回滚亦失败：${rb?.reason ?? 'unknown'}` };
    }
    onLog('新引擎前台未就绪', fgReady.reason);
    return { ok: false, exitCode: 7, reason: fgReady.reason };
  }

  const firstVerify = await deliverAndVerifyFirstSentence();
  if (!firstVerify.ok) return { ok: false, exitCode: 7, reason: firstVerify.reason };

  // —— 捕获新原生 ID 并原子回写（I-086：跨引擎时排除既有旧 ID，只接受全新诞生的 ID）——
  const captured = captureNewNativeId(deps, term, launchEngine, oldNativeId, g0.cwd || root, onLog, preExistingIds);
  if (!captured.ok) {
    const reason = `capture_timeout_after_first_sentence：${captured.reason}；${adoptHint(role)}`;
    onLog('新原生 ID 捕获失败', reason);
    return { ok: false, exitCode: 7, reason };
  }
  const newId = captured.id;
  // C263 / C265：新会话 ID 已捕获——再按具体 newId 结算一次旧会话作用域信件（绑定新 ID 的保留），
  // beforeMs 恒为停旧前 switchStartMs，绝不误清切后发出的首句。静默失败。
  try {
    resetSeatNotificationsOnSessionChange(root, role, { oldNativeId: priorNativeId, newNativeId: newId, beforeMs: switchStartMs });
  } catch { /* 通知重置失败不阻断手术 */ }
  return finalizeCapturedSession({ root, role, term, engine, launchEngine, crossEngine, explicitAgentChoice, iso1, extraArgs, handoffDir, oldId8, newId, deps, onLog, disableNativeSubagents: disableNative });
}

/**
 * I-216：换 Agent 收尾时解析新前台进程的实际 HOME（agy 标签真源）：
 * 先读 deps.hcGet(term) 的 fgPid → /proc/<fgPid>/environ 的 HOME（deps.readProcEnvVar 可注入，默认复用
 * engines.mjs），进程已退出/不可读时回退 agy 默认账号指针，再回退宿主 HOME。永不抛错。
 */
function resolveAgyActualHome(term, deps) {
  const readEnv = typeof deps?.readProcEnvVar === 'function' ? deps.readProcEnvVar : readProcEnvVar;
  try {
    const g = typeof deps?.hcGet === 'function' ? deps.hcGet(term) : null;
    if (g && !g.error && g.fgPid != null) {
      const home = readEnv(g.fgPid, 'HOME');
      if (home) return home;
    }
  } catch { /* 进程已退出/不可读：按指针兜底 */ }
  return readAgyDefaultHome() || effectiveHostHome();
}

/**
 * 阶段 098：重生收尾后尽力刷新该席位 `## 席位环境`（任何异常静默降级，绝不阻断新生流程）。
 *  · 换引擎：按新启动进程实测结果写入；新引擎无对应目录时显式传 null 清掉旧引擎过时账号/实例目录；
 *  · 同引擎：实测新活终端更新 nativeId/accountHome/instanceDir；实测不到时保留旧目录，仅更新 ID。
 *  · 真实非 mock 环境才自动执行；测试/嵌入可显式 deps.seatEnvSync === true 启用。
 */
export function syncSeatEnvAfterRotate({ root, role, engine, newNativeId, term, crossEngine = false, deps = null, onLog = () => {} } = {}) {
  try {
    if (!root || !role || !engine || !newNativeId) return { ok: false, changed: false, count: 0, skipped: true, reason: 'missing_args' };
    if (deps?.seatEnvSync === false) return { ok: false, changed: false, count: 0, skipped: true, reason: 'disabled' };
    const forced = deps?.seatEnvSync === true;
    if (!forced && (process.env.HC_BIN || isTestMode())) {
      return { ok: false, changed: false, count: 0, skipped: true, reason: 'test_mode' };
    }
    const homeDir = deps?.homeDir || osHomedir();
    const procRoot = deps?.procRoot || process.env.WATCHDOG_PROC_ROOT || '/proc';
    const getFn = typeof deps?.hcGet === 'function' ? deps.hcGet : hcGet;
    let info = null;
    try {
      info = term ? getFn(term) : null;
    } catch {
      info = null;
    }
    let entry = probeLiveSeatEnv(
      { name: role, engine, nativeId: newNativeId },
      info,
      { homeDir, procRoot, readProcEnvVar: deps?.readProcEnvVar },
    );
    if (!entry) {
      let prev = null;
      try { prev = findPersistedSeatEnv(root, role, { engine, homeDir }); } catch { prev = null; }
      entry = prev
        ? { name: role, engine, nativeId: newNativeId, accountHome: prev.accountHome ?? null, instanceDir: prev.instanceDir ?? null }
        : { name: role, engine, nativeId: newNativeId, accountHome: null, instanceDir: null };
    } else if (!crossEngine && !entry.accountHome && !entry.instanceDir) {
      // 同引擎但本次实测无目录（瞬时不可读）：保留既有目录，仅更新 nativeId。
      let prev = null;
      try { prev = findPersistedSeatEnv(root, role, { engine, homeDir }); } catch { prev = null; }
      if (prev) {
        entry = { ...entry, accountHome: prev.accountHome ?? null, instanceDir: prev.instanceDir ?? null };
      }
    }
    const res = upsertRosterSeatEnv(root, [entry], { homeDir });
    if (res?.changed) onLog(`${role} 席位环境回写`, `${res.count} 条（${engine}）`);
    return res;
  } catch (e) {
    try { onLog(`${role} 席位环境刷新失败`, String(e?.message ?? e).slice(0, 160)); } catch { /* 日志失败不阻断 */ }
    return { ok: false, changed: false, count: 0, error: e?.message ?? String(e) };
  }
}

/**
 * I-111：捕获成功后的统一收尾（roster 回写 → 隔离脚本回写 → hc 标签 → patchLatestNewSessionId →
 * 写 awaiting_new 锁 → 删 .pending-handoff.md → 日志）。execSurgery 成功分支原样抽成此函数
 * （行为与 4101c71 逐字一致），--adopt（捕获失败后宿主机 human 的人工收尾）复用同一收尾语义。
 * args: { root, role, term, engine（原引擎，仅隔离脚本回写与跨引擎日志用）, launchEngine, crossEngine,
 *         explicitAgentChoice, iso1, extraArgs, handoffDir, oldId8, newId, deps, onLog }
 * I-216：crossEngine || explicitAgentChoice 时同步刷新 codinghub.agy_home——新引擎为 agy 写入新前台进程
 * 实际 HOME；非 agy 显式置空清除旧标签（不再等下轮 watchdog 校准）。
 */
export function finalizeCapturedSession({ root, role, term, engine, launchEngine, crossEngine, explicitAgentChoice = false, iso1, extraArgs = [], handoffDir, oldId8, newId, deps, onLog, disableNativeSubagents = false }) {
  if (crossEngine) {
    updateRosterEngineAndNativeId(root, role, launchEngine, newId, onLog);
  } else {
    updateRosterNativeId(root, role, newId, onLog);
  }
  if (iso1) {
    const rw2 = rewriteRunSessionScript(engine, iso1.scriptPath, newId, extraArgs, { disableNativeSubagents });
    if (!rw2.ok) onLog('隔离脚本回写失败', rw2.reason);
  }
  const switchedAgent = crossEngine || explicitAgentChoice;
  const agyHomeLabelArg = () => `codinghub.agy_home=${launchEngine === 'agy' ? resolveAgyActualHome(term, deps) : ''}`;
  if (crossEngine) {
    // 换指定 Agent：先清旧 4 个隔离标签（置空）再设新 agent/session_id；I-216 收尾同时刷新/清除 agy 标签。
    const labelArgs = [
      'agent_panel.managed=',
      'agent_panel.profile_id=',
      'agent_panel.profile_name=',
      'agent_panel.instance_dir=',
      `agent_panel.agent=${launchEngine}`,
      `agent_panel.session_id=${newId}`,
    ];
    if (switchedAgent) labelArgs.push(agyHomeLabelArg());
    deps.hc(['label', term, ...labelArgs], 15_000);
  } else {
    const labelArgs = [`agent_panel.session_id=${newId}`];
    if (explicitAgentChoice) labelArgs.push(agyHomeLabelArg());
    deps.hc(['label', term, ...labelArgs], 15_000);
  }
  // 阶段 098：成员行已回写 ⇒ 尽力刷新 `## 席位环境`（换引擎清旧账号目录 / 同引擎更新实测环境）。
  syncSeatEnvAfterRotate({ root, role, engine: launchEngine, newNativeId: newId, term, crossEngine, deps, onLog });
  patchLatestNewSessionId(handoffDir, newId);
  writeRotateLock(root, role, { phase: 'awaiting_new', phaseStartedAt: deps.now(), newNativeId: newId, ...(crossEngine ? { engine: launchEngine } : {}) });
  // I-090：.pending-handoff.md 延至此删除（旧病灶：停旧前就删，拉新失败时主观交接永久丢失）——
  // 写完 awaiting_new 锁（新会话已捕获、接棒首句已投）才删；拉新/回滚失败路径零删除，草稿保留可重试。
  try { unlinkSync(pendingHandoffPath(root, role)); } catch { /* 硬兜底时本就不存在 */ }
  onLog('会话新生手术完成', `${role} ${oldId8} → ${String(newId).slice(0, 8)}…${crossEngine ? `（${engine} → ${launchEngine}）` : ''}（待新会话 --complete 解标）`);
  return { ok: true, exitCode: 0, newNativeId: newId };
}

// ---------- I-088：--complete 五门禁自动删老原生会话 ----------

/** C042 方案 A：删除请求体 id 键名单一常量（线上键为 camelCase sessionId，对齐 agent-panel
 *  DeleteSessionTarget 的 #[serde(rename_all = "camelCase")]）；裁决如再翻转，只改这一处。 */
const SESSIONS_DELETE_ID_KEY = 'sessionId';

/** engines.json 中 `[engine] seat = true` 的引擎 ID（按注册表顺序）。 */
function engineSeatIds() {
  const engines = loadEngines().engines || {};
  return Object.entries(engines).filter(([, spec]) => spec?.seat === true).map(([id]) => id);
}

/**
 * CLI `--engine` 可选清单（I-215）：由 engines.json 席位能力动态生成，绝不再写死引擎名单。
 */
export function cliEngineChoices() {
  return engineSeatIds();
}

/**
 * agent-panel 删除 API 支持的引擎集合（I-215）：= 配置声明的席位引擎（engines.json `seat = true`）；
 * agy 对外一律映射为 antigravity（别名保留），zcode 等非席位引擎自动排除。
 */
export function panelDeleteAgents() {
  const agents = new Set(engineSeatIds());
  if (agents.has('agy')) agents.add('antigravity');
  return agents;
}
/** 删除请求超时（socket 离线/无响应快速失败，绝不阻塞 --complete 退出 0）。 */
const PANEL_DELETE_TIMEOUT_MS = 10_000;

/** agent-panel Unix Socket 路径：$AGENT_PANEL_UNIX_SOCKET 优先，否则 ${XDG_RUNTIME_DIR || /run/user/<uid>}/codinghub-agent-panel.sock。 */
function resolveAgentPanelSocketPath() {
  if (process.env.AGENT_PANEL_UNIX_SOCKET) return process.env.AGENT_PANEL_UNIX_SOCKET;
  const runtimeDir = process.env.XDG_RUNTIME_DIR || `/run/user/${process.getuid()}`;
  return join(runtimeDir, 'codinghub-agent-panel.sock');
}

/**
 * I-088：经 agent-panel Unix Socket POST /api/v1/sessions/delete 彻底删除老原生会话。
 * agy 映射为 antigravity；非白名单引擎/空 ID/socket 离线/非 200/超时一律仅返回 { ok:false, reason }
 * 记入 rotate.log，绝不抛错、绝不阻塞 --complete（退出码仍 0）。opts.deps.deleteOldSession 可注入单测。
 */
export async function deleteOldNativeSessionViaPanel(oldEngine, oldId, opts = {}) {
  const agent = oldEngine === 'agy' ? 'antigravity' : String(oldEngine ?? '').trim();
  const allowed = panelDeleteAgents();
  if (!allowed.has(agent)) {
    return { ok: false, reason: `引擎 ${agent || '(空)'} 不在 agent-panel 删除白名单（${[...allowed].join('/')}）` };
  }
  const id = String(oldId ?? '').trim();
  if (!id || id === '?' || id === '—') return { ok: false, reason: 'old_session_id 为空，拒绝删除' };
  const injected = typeof opts?.deps?.deleteOldSession === 'function' ? opts.deps.deleteOldSession : null;
  if (injected) {
    try {
      const r = await injected(agent, id);
      return r && typeof r === 'object' ? r : { ok: Boolean(r), reason: r ? '' : 'deleteOldSession 注入返回假值' };
    } catch (e) {
      return { ok: false, reason: `deleteOldSession 注入异常：${e?.message ?? e}` };
    }
  }
  // 单一常量收敛删除体 id 键名（C042 方案 A：sessionId）——绝不散落
  const body = JSON.stringify({ items: [{ agent, [SESSIONS_DELETE_ID_KEY]: id }] });
  const socketPath = resolveAgentPanelSocketPath();
  return new Promise((resolve) => {
    let settled = false;
    let timer = null;
    const done = (r) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      resolve(r);
    };
    try {
      const req = httpRequest({
        socketPath,
        path: '/api/v1/sessions/delete',
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) },
        timeout: PANEL_DELETE_TIMEOUT_MS,
      }, (res) => {
        const chunks = [];
        res.on('data', (c) => { chunks.push(c); if (Buffer.concat(chunks).length > 65_536) res.destroy(); });
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          if (res.statusCode !== 200) done({ ok: false, reason: `agent-panel 返回 HTTP ${res.statusCode}：${text.slice(0, 120)}` });
          else done({ ok: true, response: text.slice(0, 200) });
        });
        res.on('error', () => done({ ok: false, reason: `agent-panel 响应读取失败（HTTP ${res.statusCode}）` }));
      });
      req.on('timeout', () => req.destroy(new Error(`timeout（>${PANEL_DELETE_TIMEOUT_MS}ms）`)));
      req.on('error', (e) => done({ ok: false, reason: `agent-panel socket 不可达：${e?.message ?? e}` }));
      req.end(body);
    } catch (e) {
      done({ ok: false, reason: `agent-panel 请求构造失败：${e?.message ?? e}` });
    }
    timer = setTimeout(() => done({ ok: false, reason: `agent-panel 删除请求超时（>${PANEL_DELETE_TIMEOUT_MS}ms）` }), PANEL_DELETE_TIMEOUT_MS + 1_000);
  });
}

/** 只读解析 LATEST.md YAML 头单引号标量字段（yamlField 同形；缺失/损坏返回 {}，永不抛错）。 */
function parseLatestYamlHead(handoffDir) {
  const meta = {};
  let text = '';
  try { text = readFileSync(join(handoffDir, 'LATEST.md'), 'utf8'); } catch { return meta; }
  const end = text.indexOf('\n---', 4); // 首个 YAML 块结束
  const head = end < 0 ? text : text.slice(0, end);
  for (const line of head.split('\n')) {
    const m = /^([A-Za-z_][A-Za-z0-9_]*): '(.*)'\s*$/.exec(line);
    if (m) meta[m[1]] = m[2].replace(/''/g, "'");
  }
  return meta;
}

/** I-088 门禁②：新会话盘上真实存在。agy 兼容隔离账号 HOME：优先从 g.fgPid 读 /proc/<pid>/environ
 *  的 HOME 检查 <HOME>/.gemini/antigravity-cli/conversations/<newId>.db 或 brain/<newId>；其余引擎走
 *  nativeFileExists。 */
function newSessionOnDisk(newEngine, newId, g, deps) {
  const nativeFileExistsFn = deps.nativeFileExists ?? nativeFileExists;
  if (newEngine === 'agy') {
    const home = (g?.fgPid != null ? readProcEnvVar(g.fgPid, 'HOME') : null) || expandTilde('~');
    const convDir = join(home, '.gemini', 'antigravity-cli', 'conversations');
    const brainDir = join(home, '.gemini', 'antigravity-cli', 'brain', String(newId));
    return existsSync(join(convDir, `${newId}.db`)) || existsSync(brainDir);
  }
  return nativeFileExistsFn(newEngine, newId);
}

/**
 * I-088 纯判定：--complete 解标前（用解锁前快照）逐条核验五道硬门禁，全过才允许删老原生会话
 * （「宁可不删，绝不误删」）。deps.nativeFileExists / deps.nativeProcessAlive 可注入单测。
 * 返回 { ok, reason }：ok=false 时 reason 为首道未过门禁的可读原因。
 */
export function evaluateOldSessionCleanupGates({ state, lock, latestMeta, g, oldEngine, oldId, newEngine, newId, handoffDir, deps = {} }) {
  // ① 锁处 awaiting_new 且未被 watchdog 判 blocked（且 lifecycle === 'rotating'）
  if (!(state === 'rotating' && lock?.phase === 'awaiting_new' && !lock?.blocked)) {
    return { ok: false, reason: `锁态非 awaiting_new（lifecycle=${state ?? 'null'}、phase=${lock?.phase ?? '无锁'}${lock?.blocked ? '、blocked=true' : ''}）` };
  }
  // ② new_session_id 非空且盘上真实存在
  if (!newId || newId === '?' || newId === '—') return { ok: false, reason: 'new_session_id 为空' };
  if (!newSessionOnDisk(newEngine, newId, g, deps)) {
    return { ok: false, reason: `新会话 ${String(newId).slice(0, 12)}… 在 ${newEngine ?? '?'} 盘上不存在` };
  }
  // ③ old_session_id 非空且与新 ID 不同
  if (!oldId || oldId === '?' || oldId === '—') return { ok: false, reason: 'old_session_id 为空' };
  if (oldId === newId) return { ok: false, reason: `old_session_id 与 new_session_id 相同（${String(oldId).slice(0, 12)}…），拒绝删除` };
  // ④ 终端在线、新引擎已在前台且老原生进程已退出
  if (g?.error || g?.state !== 'live') return { ok: false, reason: `终端不在线（${g?.error || g?.state || '未知'}）` };
  if (!isTargetEngineRunning(g, getEngineSpec(newEngine))) return { ok: false, reason: `新引擎 ${newEngine ?? '?'} 未在前台运行` };
  const nativeProcessAliveFn = deps.nativeProcessAlive ?? nativeProcessAlive;
  const isoOpts = {};
  const agyHome = g?.labels?.['codinghub.agy_home'] || (g?.fgPid != null ? readProcEnvVar(g.fgPid, 'HOME') : null);
  const claudeConfigDir = g?.fgPid != null ? readProcEnvVar(g.fgPid, 'CLAUDE_CONFIG_DIR') : null;
  const codexHome = g?.fgPid != null ? readProcEnvVar(g.fgPid, 'CODEX_HOME') : null;
  const kimiHome = g?.fgPid != null ? readProcEnvVar(g.fgPid, 'KIMI_CODE_HOME') : null;
  if (agyHome) isoOpts.agyHome = agyHome;
  if (claudeConfigDir) isoOpts.claudeConfigDir = claudeConfigDir;
  if (codexHome) isoOpts.codexHome = codexHome;
  if (kimiHome) isoOpts.kimiHome = kimiHome;
  const alive = Object.keys(isoOpts).length > 0
    ? nativeProcessAliveFn(oldEngine, oldId, isoOpts)
    : nativeProcessAliveFn(oldEngine, oldId);
  if (alive) return { ok: false, reason: `老原生进程仍存活（${oldEngine} ${String(oldId).slice(0, 12)}…），严禁删除` };
  // ⑤ LATEST 归档快照存在且非空
  const snapName = String(latestMeta?.handoff_snapshot ?? '');
  if (!snapName || /[\\/]/.test(snapName) || snapName.includes('..')) {
    return { ok: false, reason: `handoff_snapshot 非法或缺失（${snapName || '空'}）` };
  }
  let snapSize = 0;
  try { snapSize = statSync(join(handoffDir, 'archive', snapName)).size; } catch { snapSize = 0; }
  if (snapSize <= 0) return { ok: false, reason: `归档快照 archive/${snapName} 不存在或为空` };
  return { ok: true, reason: '' };
}

// ---------- 子命令 ----------

function failCli(code, msg) {
  console.error(msg);
  if (cliLogCtx) appendRotateLog(cliLogCtx.root, cliLogCtx.role, 'CLI 失败', `${msg}（exit ${code}）`);
  process.exit(code);
}

/**
 * 还回暂存的 PTY 未发草稿（阶段 059 → 079 S7 改邮局暂存）：读 work/mail/<role>/.stash/ 内
 * pending_restore / manual_clear 态暂存（含 migrateLegacyHandoffs 已迁移的旧 .stashed-draft.txt），合并
 * 经 herdr-core framed bracketed-paste（deps.pasteNoEnter 注入 / deps.herdrSocketPath 显式 socket）
 * 无回车原样还回目标终端输入框；成功后删除暂存两件套并记 mail.log；失败/跳过则保留暂存不丢数据并记
 * onLog 原因。旧 .stashed-draft.txt 兑底路径保留（迁移失败的残留；cmdForce 捕获经本函数首行迁移落入
 * 邮局后同样走邮局分支）。日志仅记字符数（严禁打印草稿原文）；任何异常吞掉绝不阻塞主流程退出码。
 * 返回 { restored }。
 */
export async function restoreStashedDraftIfAny(root, role, term, deps, onLog, engine = null) {
  // ① 邮局暂存（含已迁移旧文件）：先幂等迁移旧 .stashed-draft.txt / .inbox，再读 pending_restore|manual_clear
  try { migrateLegacyHandoffs(root, role); } catch { /* 迁移失败走下方旧路径兑底 */ }
  const stashes = listMailRestoreStashes(root, role);
  if (stashes.length > 0) {
    const joined = stashes.map((s) => s.text).join('\n');
    let res = null;
    try {
      res = await pasteTextNoEnter(term, joined, { pasteFn: deps.pasteNoEnter, socketPath: deps.herdrSocketPath });
    } catch (e) {
      res = { ok: false, error: String(e?.message ?? e) };
    }
    if (res?.ok) {
      for (const s of stashes) deleteMailStashFiles(root, role, s.stashId);
      onLog('已无回车还回 PTY 草稿（邮局暂存）', `${joined.length} 字符`);
      logRestoreSgrNoiseIfAny(root, role, term, deps, onLog, engine);
      console.log(`✓ 已无回车还回 PTY 草稿（${joined.length} 字符，邮局暂存已清理）`);
      return { restored: true };
    }
    const why = res?.skipped ? `跳过（${String(res?.reason ?? 'unknown').slice(0, 80)}）` : `失败（${String(res?.error ?? 'unknown').slice(0, 120)}）`;
    onLog('PTY 草稿还回未完成', `${why}；邮局暂存保留（${joined.length} 字符）不丢数据`);
    return { restored: false };
  }
  // ② 旧 .stashed-draft.txt 兑底（迁移失败的残留；与 059 行为逐字一致）
  let stashPath = '';
  let stashed = '';
  try {
    stashPath = join(getHandoffDir(root, role), STASHED_DRAFT_FILENAME);
    stashed = readStashedDraft(stashPath);
  } catch { return { restored: false }; }
  if (!stashed) return { restored: false };
  let res = null;
  try {
    res = await pasteTextNoEnter(term, stashed, { pasteFn: deps.pasteNoEnter, socketPath: deps.herdrSocketPath });
  } catch (e) {
    res = { ok: false, error: String(e?.message ?? e) };
  }
  if (res?.ok) {
    clearStashedDraft(stashPath);
    onLog('已无回车还回 PTY 草稿', `${stashed.length} 字符`);
    logRestoreSgrNoiseIfAny(root, role, term, deps, onLog, engine);
    console.log(`✓ 已无回车还回 PTY 草稿（${stashed.length} 字符，暂存已清理）`);
    return { restored: true };
  }
  const why = res?.skipped ? `跳过（${String(res?.reason ?? 'unknown').slice(0, 80)}）` : `失败（${String(res?.error ?? 'unknown').slice(0, 120)}）`;
  onLog('PTY 草稿还回未完成', `${why}；暂存保留（${stashed.length} 字符）不丢数据`);
  return { restored: false };
}

/**
 * D4 #4（C154 二.4 ③）：还回人类草稿后读一次输入框；见 SGR 滚轮噪声只经 onLog 记 restore_sgr_noise，
 * 绝不发任何按键、绝不自动清空、绝不记录草稿原文（人类草稿不提交，不冒险）。
 * 未注入 deps.hc 的旧调用静默兼容；读屏失败/异常一律吞掉，绝不阻塞还回结果与 { restored } 返回形状。
 */
function logRestoreSgrNoiseIfAny(root, role, term, deps, onLog, engine) {
  if (typeof deps?.hc !== 'function') return;
  try {
    let eng = engine;
    if (eng === null || eng === undefined) {
      try {
        const r = parseRoster(root);
        eng = r?.members?.find((m) => m.role === role || m.name === role)?.engine ?? '';
      } catch { eng = ''; }
    }
    const rd = deps.hc(['read', term], 8_000);
    if (rd && !rd.error && (!Number.isInteger(rd.status) || rd.status === 0)) {
      const unwrapped = unwrapHcReadScreenText(rd.out ?? '');
      // 原始屏交 locateInput：SGR 鼠标上报须在剥 ANSI 前判噪，否则 ESC 形态会被 stripAnsi 吞掉。
      if (unwrapped.ok && locateInput(unwrapped.text, getInputSpec(eng))?.noise === true) {
        if (typeof onLog === 'function') {
          onLog('restore_sgr_noise', `${term} 贴回草稿后输入框检测到 SGR 滚轮噪声（未自动清空，保留人类草稿）`);
        }
      }
    }
  } catch { /* 读屏失败绝不阻塞还回结果 */ }
}

/** 邮局暂存读器（rotate 本地实现，防 mail.mjs 新增导出面）：.stash/<id>.md + 同名 .json（0600 元数据）。 */
function listMailRestoreStashes(root, role) {
  const dir = join(root, 'work', 'mail', role, '.stash');
  const out = [];
  let names = [];
  try { names = readdirSync(dir); } catch { return out; }
  for (const f of names) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    const stashId = f.slice(0, -'.json'.length);
    try {
      const meta = JSON.parse(readFileSync(join(dir, f), 'utf8'));
      if (meta?.state !== 'pending_restore' && meta?.state !== 'manual_clear') continue;
      const text = readFileSync(join(dir, `${stashId}.md`), 'utf8');
      out.push({ stashId, text });
    } catch { /* 坏暂存让路 */ }
  }
  return out;
}

function deleteMailStashFiles(root, role, stashId) {
  const dir = join(root, 'work', 'mail', role, '.stash');
  for (const suffix of ['.md', '.json']) {
    try { unlinkSync(join(dir, `${stashId}${suffix}`)); } catch { /* 已不存在 */ }
  }
  // D1 事件表：暂存删除须留观测链（rotate 还回路径；投递员删除路径由 courier.mjs 自记）
  try { appendMailLog(root, role, 'stash_deleted', { to: role, id: stashId, reason: 'rotate_restored' }); } catch { /* 日志失败不阻塞还回 */ }
}

/** CLI 入口 resolveContext 成功后置位 { root, role }：failCli 同步把错误行落盘 rotate.log（I-090）。 */
let cliLogCtx = null;

function resolveContext(opts) {
  const root = findProjectRoot(opts.projectRoot);
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    failCli(3, '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  }
  const roster = parseRoster(root);
  const member = roster.members.find((m) => m.role === opts.role);
  if (!member || !member.hcTerm || member.hcTerm === '—') {
    failCli(3, `roster 无职位 "${opts.role}" 或未锁定 hc 终端名；现有: ${roster.members.map((m) => m.role).join(', ') || '（空）'}`);
  }
  return { root, roster, member };
}

async function readTermLabels(deps, term) {
  const g = deps.hcGet(term);
  return { g, labels: g.error ? {} : (g.labels ?? {}) };
}

async function cmdPrepare({ root, roster, member, caller, opts, deps, onLog: _onLog }) {
  assertWritableRoot(root, 'rotate.prepare');
  const role = member.role;
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  // 权限校验一律先于状态判定（未授权调用不得借状态差异探测任何信息）
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, null, 'prepare')) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --prepare（仅目标角色自身或宿主机 human）`);
  }
  if (state) failCli(5, `✗ ${role} 已处于 ${state}，禁止重复 --prepare（如需强切/取消走 --force / --cancel）`);
  // 旧锁卫生：持锁进程仍活着且非本进程 ⇒ 视为并发冲突；死锁残留则覆盖
  const stale = readRotateLock(root, role);
  if (stale && stale.pid !== process.pid && deps.isPidAlive(stale.pid)) {
    failCli(5, `✗ ${role} 存在活跃新生锁（pid=${stale.pid} phase=${stale.phase}），疑似并发手术，拒绝`);
  }
  const g = deps.hcGet(member.hcTerm);
  const labels1 = g.error ? {} : (g.labels ?? {});
  const oldNativeId = extractIdFromArgv(member.engine, g.fgArgv)
    ?? (labels1['agent_panel.session_id'] || null)
    ?? (member.nativeId && member.nativeId !== '—' ? member.nativeId : null)
    ?? ((!g.error && member.engine && (g.fgPid || g.pid))
      ? (() => {
          const hit = lookupNativeIdByEngine(member.engine, { pid: g.fgPid, termPid: g.pid, cwd: g.cwd || root, fgArgv: g.fgArgv })?.nativeId;
          return hit && hit !== '?' && hit !== '—' ? hit : null;
        })()
      : null);
  // CLI 显式指定目标引擎/模型/思考等级 → 写入锁 target 字段（换指定 Agent 重生的唯一权威记录处）
  const target = {};
  if (opts.engine) target.engine = opts.engine;
  if (opts.model) target.model = opts.model;
  if (opts.effort) target.effort = opts.effort;
  const now = deps.now();
  ensureHandoffDirs(root, role);
  writeRotateLock(root, role, {
    pid: process.pid,
    startedAt: now,
    phaseStartedAt: now,
    mode: 'auto',
    phase: 'preparing',
    retryCount: 0,
    oldNativeId: oldNativeId ?? null,
    hcTerm: member.hcTerm,
    engine: member.engine ?? null,
    ...(Object.keys(target).length ? { target } : {}),
  });
  const r = setHcLifecycle(member.hcTerm, 'rotating');
  if (r.status !== 0) {
    deleteRotateLock(root, role);
    failCli(7, `✗ hc label 写入失败：${String(r.err || r.out).slice(0, 120)}`);
  }
  console.log(`✓ ${role} 已挂 rotating（auto · 旧会话 ${sessionId8(oldNativeId)}）——请尽快写 ${join('work', 'handoffs', role, PENDING_HANDOFF_FILENAME)} 后执行 --exec`);
  return 0;
}

export async function cmdExec({ root, roster, member, caller, opts, deps, onLog }) {
  const role = member.role;
  // --hard-fallback 是 watchdog/面板（宿主机）拉起路径专用：hc 终端内调用方（含目标自身）带此标志一律拒绝，
  // 防"跳过交接质检直接硬切"绕过 S2 硬规则（质检不过即打回、绝不停旧进程）。宿主调用方及其 detached worker 放行。
  if (opts.hardFallback && caller.inHc) {
    failCli(4, `✗ 权限拒绝：--hard-fallback 仅供宿主机 watchdog/面板路径使用，hc 终端内调用方禁止绕过交接质检`);
  }
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, state, 'exec')) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --exec（仅目标角色自身或宿主机 human）`);
  }
  if (state !== 'rotating') failCli(5, `✗ ${role} 当前未处于 rotating（实际: ${state ?? '正常'}），--exec 仅在新生中可用`);
  const lock = readRotateLock(root, role);
  if (!lock) failCli(5, `✗ 缺少 ${ROTATE_LOCK_FILENAME}（先 --prepare 再 --exec）`);

  // 机械质检（打回路径绝不停旧进程：本函数在此返回，后续手术根本不会启动）
  const hardFallback = opts.hardFallback;
  let pendingText = '';
  if (!hardFallback) {
    const pendingFile = pendingHandoffPath(root, role);
    try { pendingText = readFileSync(pendingFile, 'utf8'); } catch {
      failCli(6, `✗ 质检打回：找不到 ${join('work', 'handoffs', role, PENDING_HANDOFF_FILENAME)}（先由老会话写完再 --exec）`);
    }
    const qc = validatePendingHandoff(pendingText);
    if (!qc.ok) {
      failCli(6, `✗ 质检打回（未动任何进程/终端）：\n  - ${qc.reasons.join('\n  - ')}\n  请补写核心段落后重新 --exec；如需放弃走 --cancel。`);
    }
  }

  if (opts.detachedWorker || opts.inline) {
    // 显式 CLI 目标参数优先于锁内 target（合并后传入手术）
    const cliTarget = {};
    if (opts.engine) cliTarget.engine = opts.engine;
    if (opts.model) cliTarget.model = opts.model;
    if (opts.effort) cliTarget.effort = opts.effort;
    const res = await execSurgery({ root, member, lock, hardFallback, fullAccess: roster.fullAccess ?? true, deps, onLog, target: cliTarget, mode: roster.mode, roster });
    if (res.rolledBack === true) await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
    if (!res.ok) failCli(res.exitCode, `✗ 手术失败：${res.reason}（锁留 ${lock.phase} 交 watchdog 死锁检测；可用 --force/--cancel 人工介入）`);
    console.log(`✓ 新原生 ID：${res.newNativeId}（新会话读 LATEST.md 喊话后执行 --complete 解标）`);
    return res.exitCode;
  }

  // 默认：脱离当前进程组拉起后台手术进程（防停旧进程误杀轮换脚本自身，D-014 第 2 条）；
  // 显式 CLI 目标参数原样透传给手术进程（保持「显式 CLI 参数优先」语义，由手术内部再与锁 target 合并）
  const child = spawn(
    process.execPath,
    [fileURLToPath(import.meta.url), role, '--detached-worker', '--project-root', root,
      ...(opts.hardFallback ? ['--hard-fallback'] : []),
      ...(opts.engine ? ['--engine', opts.engine] : []),
      ...(opts.model ? ['--model', opts.model] : []),
      ...(opts.effort ? ['--effort', opts.effort] : [])],
    { detached: true, stdio: 'ignore' }
  );
  child.unref();
  console.log(`✓ 质检通过，后台手术进程已脱离拉起（pid=${child.pid}）；本进程退出，原壳即将换新`);
  return 0;
}

export async function cmdComplete({ root, roster: _roster, member, caller, deps, onLog }) {
  assertWritableRoot(root, 'rotate.complete');
  const role = member.role;
  const { labels, g } = await readTermLabels(deps, member.hcTerm); // g＝解锁前终端快照（I-088 门禁④/②用）
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  const lock = readRotateLock(root, role);
  // CLI 层细化（严于纯函数 canIntervene）：--complete 仅「新会话自身接棒后（awaiting_new 且未被 watchdog 判 blocked）」
  // 或「宿主机 human」可解；preparing 期老会话 / rotating_blocked 角色（含 leader 自己）不得自解；
  // --complete 不在 leader 介入手段内（leader 用 revive / --force / --cancel）。
  if (caller.role === 'human') {
    if (!state) failCli(5, `✗ ${role} 当前无进行中的新生（无标签亦无锁）`);
  } else if (caller.role === role) {
    const ready = state === 'rotating' && lock && lock.phase === 'awaiting_new' && !lock.blocked;
    if (!ready) {
      failCli(4, `✗ 权限拒绝：仅新会话接棒后或宿主机 human 可解标（当前 lifecycle=${state ?? 'null'}${lock ? `、phase=${lock.phase}${lock.blocked ? '、blocked=true' : ''}` : '、无锁'}）`);
    }
  } else {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --complete（--complete 不在介入手段内：仅新会话自身或宿主机 human；leader 请用 revive / --force / --cancel）`);
  }
  // I-088：先用解锁前快照（state/lock/g/LATEST 头）跑五门禁（纯判定，零副作用），解标冲刷后全过才删。
  // 权威字段全部从 .rotate.lock 与 LATEST.md YAML 头读取——Agent 不找不传不碰任何会话 ID。
  const handoffDir = getHandoffDir(root, role);
  const latestMeta = parseLatestYamlHead(handoffDir);
  const oldEngine = latestMeta.previous_engine || lock?.engine || member.engine || null;
  const newEngine = latestMeta.engine || lock?.engine || member.engine || null;
  const oldId = latestMeta.old_session_id || lock?.oldNativeId || null;
  const newId = latestMeta.new_session_id || lock?.newNativeId || null;
  const gates = evaluateOldSessionCleanupGates({ state, lock, latestMeta, g, oldEngine, oldId, newEngine, newId, handoffDir, deps });
  const r = setHcLifecycle(member.hcTerm, '');
  if (r.status !== 0) failCli(7, `✗ 清除 lifecycle 标签失败：${String(r.err || r.out).slice(0, 120)}`);
  deleteRotateLock(root, role);
  const flush = flushInboxQueue(root, role, member.hcTerm, { onLog });
  // I-134：接棒/写作通知随新生结束作废（未读才作废；已读与在途信不动）。
  const rotateExpired = expirePendingRotateMail(root, role, 'rotate_completed');
  if (rotateExpired.expired.length > 0) onLog('作废未读新生通知', `${rotateExpired.expired.length} 封（rotate_completed）`);
  console.log(`✓ ${role} 新生解标完成（旧信箱迁移 ${flush.flushed} 封入邮局并已唤醒投递员${flush.corrupt ? `，坏信留置 ${flush.corrupt}` : ''}${rotateExpired.expired.length ? `；作废未读新生通知 ${rotateExpired.expired.length} 封` : ''}）`);
  // I-088：五门禁全过 ⇒ 解标冲刷完毕后经 agent-panel POST /api/v1/sessions/delete 彻底删除老原生会话
  // （agy→antigravity）；任一门禁不过或删除失败 ⇒ 打印跳过原因并落盘 rotate.log，零删除调用，
  // 绝不阻塞 --complete 正常退出 0。
  if (!gates.ok) {
    onLog('老原生会话删除跳过', gates.reason);
  } else {
    const piCleanupOpts = oldEngine === 'pi'
      ? {
          pid: g?.pid ?? g?.fgPid ?? null,
          home: deps.piHome ?? process.env.HOME ?? null,
          ...(deps.piSessionsDir ? { sessionsDir: deps.piSessionsDir } : {}),
          ...(deps.procRoot ? { procRoot: deps.procRoot } : {}),
        }
      : null;
    const piKnownStems = (oldEngine === 'pi' && typeof deps.cleanupPiArtifacts !== 'function')
      ? findPiMatchingSessionStems(oldId, piCleanupOpts)
      : [];
    const del = await deleteOldNativeSessionViaPanel(oldEngine, oldId, { deps });
    if (del.ok) {
      onLog('老原生会话已彻底删除', `${oldEngine} ${String(oldId).slice(0, 12)}…（五门禁全过）`);
      console.log(`✓ 老原生会话已彻底删除（${oldEngine} ${String(oldId).slice(0, 8)}…）`);
      if (oldEngine === 'pi') {
        try {
          const cleanupFn = typeof deps.cleanupPiArtifacts === 'function'
            ? deps.cleanupPiArtifacts
            : cleanupPiSessionArtifacts;
          const cleaned = await cleanupFn(oldId, {
            ...piCleanupOpts,
            knownStems: piKnownStems,
          });
          const dirs = Array.isArray(cleaned?.removedDirs) ? cleaned.removedDirs : [];
          const files = Array.isArray(cleaned?.removedFiles) ? cleaned.removedFiles : [];
          const errs = Array.isArray(cleaned?.errors) ? cleaned.errors : [];
          if (dirs.length > 0 || files.length > 0) {
            const preview = [...dirs, ...files].slice(0, 6).join(', ');
            onLog('pi 老会话残留清理', `dirs=${dirs.length} files=${files.length}（${preview}）`);
          } else if (errs.length > 0) {
            onLog('pi 老会话残留清理异常', errs.slice(0, 3).join('; '));
          } else {
            onLog('pi 老会话残留清理', 'dirs=0 files=0（无残留）');
          }
        } catch (e) {
          onLog('pi 老会话残留清理异常', String(e?.message ?? e));
        }
      }
    } else {
      onLog('老原生会话删除跳过', del.reason);
    }
  }
  // 阶段 059：解标冲刷与老会话清理完毕 ⇒ 无回车还回暂存的 PTY 未发草稿（失败保留暂存，绝不阻塞退出码 0）
  await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
  return 0;
}

/**
 * I-111：--adopt 人工收尾——新引擎捕获超时（旧 agy 隔离账号 HOME → 新 claude 跨引擎新生失败等场景）
 * 后，新原生会话实际已在前台运行，由宿主机 human 一键完成收尾（取代 2026-11-30 的人工脚本）。
 * 权限：仅 caller.role === 'human'（宿主机；任何 hc 终端内代理含 leader 一律退出码 4）。
 * 前置（不满足退出码 5）：.rotate.lock 存在、member.hcTerm 在场、前台运行目标引擎
 * （lock.target?.engine || lock.engine || member.engine，用 isTargetEngineRunning 判定）。
 * 反查：以候选 HOME 新解析器至多轮询 10 秒（ROTATE_ADOPT_WAIT_MS 仅测试注入），ID 不得等于
 * lock.oldNativeId；失败退出码 7 并打印最后反查 how。成功：finalizeCapturedSession（跨引擎 =
 * 目标引擎 ≠ roster 第 2 列现值）→ setHcLifecycle('rotating') → writeRotateLock(awaiting_new,
 * blocked:false, newNativeId) → 日志「human adopt 收尾」→ 打印下一步「新会话执行 --complete」；
 * roster 已是该 ID 且锁已 awaiting_new 时幂等退出码 0（零重复写）。
 */
async function cmdAdopt({ root, roster, member, caller, deps, onLog }) {
  assertWritableRoot(root, 'rotate.adopt');
  const role = member.role;
  // 权限校验一律先于状态判定（未授权调用不得借状态差异探测任何信息）
  if (caller.role !== 'human') {
    failCli(4, `✗ 权限拒绝：--adopt 仅宿主机 human 可用（当前身份 ${caller.role}，inHc=${caller.inHc}）；hc 终端内代理（含 leader）绝不允许代为收尾`);
  }
  const lock = readRotateLock(root, role);
  if (!lock) failCli(5, `✗ 缺少 ${ROTATE_LOCK_FILENAME}（--adopt 仅用于新生捕获失败后的人工收尾）`);
  const engine = (lock.target && typeof lock.target === 'object' && lock.target.engine) || lock.engine || member.engine;
  const g = deps.hcGet(member.hcTerm);
  if (g.error) failCli(5, `✗ 终端 ${member.hcTerm} 不可读（${g.error}）——${role} 的 hcTerm 不在场`);
  if (!isTargetEngineRunning(g, getEngineSpec(engine))) {
    failCli(5, `✗ 前台未运行目标引擎 ${engine ?? '?'}，拒绝 --adopt（先确认新会话确实已在该终端前台拉起）`);
  }
  // 以新解析器（候选 HOME 反查）至多轮询 10 秒捕获新原生 ID；argv 直提优先，ID 不得等于旧 ID
  const deadline = deps.now() + (Number(process.env.ROTATE_ADOPT_WAIT_MS) || 10_000);
  let captured = null;
  let lastHow = '';
  for (;;) {
    const gg = deps.hcGet(member.hcTerm);
    if (!gg.error) {
      let id = extractIdFromArgv(engine, gg.fgArgv);
      if (!id && (gg.fgPid || gg.pid)) {
        const look = lookupNativeIdByEngine(engine, { pid: gg.fgPid, termPid: gg.pid, cwd: gg.cwd || root, fgArgv: gg.fgArgv });
        lastHow = String(look?.how ?? '');
        id = look?.nativeId;
      }
      if (id && id !== '?' && id !== '—' && id !== lock.oldNativeId) {
        captured = id;
        break;
      }
    }
    if (deps.now() >= deadline) break;
    deps.sleep(deps.pollMs());
  }
  if (!captured) {
    failCli(7, `✗ --adopt 反查未命中目标引擎 ${engine ?? '?'} 新原生 ID（最后反查：${lastHow || '未执行反查'}）——请人工核对新会话后重试`);
  }
  // 幂等：roster 第 4 列已是该 ID 且锁已 awaiting_new ⇒ 不重复写，打印后退出码 0
  const lockNow = readRotateLock(root, role);
  const rosterNow = parseRoster(root);
  const meNow = rosterNow.members.find((m) => m.role === role);
  if (lockNow?.phase === 'awaiting_new' && meNow?.nativeId === captured) {
    console.log(`✓ ${role} 的 adopt 收尾早已完成（roster 第 4 列与锁均已是 ${String(captured).slice(0, 8)}…）——幂等跳过；下一步：新会话执行 node scripts/rotate.mjs ${role} --complete`);
    return 0;
  }
  const crossEngine = Boolean(meNow?.engine && engine !== meNow.engine);
  // I-216：adopt 若锁里带显式目标引擎，同样按「换指定 Agent」收尾刷新 codinghub.agy_home。
  const explicitAgentChoice = Boolean(lock.target && typeof lock.target === 'object' && lock.target.engine);
  const iso1 = resolveInstanceScript(g?.labels, g?.fgArgv, g?.argv);
  finalizeCapturedSession({
    root,
    role,
    term: member.hcTerm,
    engine: meNow?.engine || engine,
    launchEngine: engine,
    crossEngine,
    explicitAgentChoice,
    iso1,
    extraArgs: [],
    handoffDir: ensureHandoffDirs(root, role),
    oldId8: sessionId8(lock.oldNativeId),
    newId: captured,
    deps,
    onLog,
  });
  setHcLifecycle(member.hcTerm, 'rotating');
  writeRotateLock(root, role, { phase: 'awaiting_new', blocked: false, phaseStartedAt: deps.now(), newNativeId: captured });
  onLog('human adopt 收尾', `${role} 原生会话id → ${String(captured).slice(0, 8)}…${crossEngine ? `（roster 第 2 列 → ${engine}）` : ''}`);
  console.log(`✓ human adopt 收尾完成：${role} 新原生 ID ${captured}（生命周期标签已置 rotating、锁 awaiting_new）；下一步：新会话执行 node scripts/rotate.mjs ${role} --complete`);
  return 0;
}

function resolveForceInputWaitMs(deps) {
  if (typeof deps?.forceInputWaitMs === 'function') return Math.max(0, Number(deps.forceInputWaitMs()) || 0);
  if (typeof deps?.forceInputWaitMs === 'number' && Number.isFinite(deps.forceInputWaitMs)) return Math.max(0, deps.forceInputWaitMs);
  if (process.env.ROTATE_FORCE_INPUT_WAIT_MS !== undefined) {
    const v = Number(process.env.ROTATE_FORCE_INPUT_WAIT_MS);
    return Number.isFinite(v) && v >= 0 ? v : 2_500;
  }
  const poll = typeof deps?.pollMs === 'function' ? deps.pollMs() : POLL_MS();
  return poll <= 50 ? Math.min(150, Math.max(40, poll * 3)) : 2_500;
}

/**
 * I-152：--force 在 `hc interrupt` 后有界等待输入框重新出现/稳定（7501 非 hold + Stage 081 定位为
 * ready/draft/placeholder），超时按认不准返回 { settled:false, reason }（不暂存草稿）。
 */
function waitForceInputBoxReady(deps, term, engine) {
  const waitMs = resolveForceInputWaitMs(deps);
  const pollInterval = Math.max(1, Number(deps?.pollMs?.() ?? POLL_MS()) || 40);
  const startMs = deps.now();
  const deadline = startMs + waitMs;
  const maxPolls = waitMs === 0 ? 1 : Math.max(1, Math.ceil(waitMs / pollInterval) + 2);
  let polls = 0;
  let lastReason = 'ambiguous';
  for (;;) {
    polls++;
    let st = { ok: false, reason: 'hc_get_failed' };
    try {
      st = parseTerminalStatusDecision(deps.hc(['get', term], 5_000), engine);
    } catch {
      st = { ok: false, reason: 'hc_get_failed' };
    }
    if (!st.ok) {
      lastReason = st.reason || 'status_hold';
    } else {
      try {
        const rd = deps.hc(['read', term], 8_000);
        if (!rd || rd.error || (Number.isInteger(rd.status) && rd.status !== 0)) {
          lastReason = 'read_failed';
        } else {
          const unwrapped = unwrapHcReadScreenText(rd.out ?? '');
          if (!unwrapped.ok) {
            lastReason = unwrapped.reason;
          } else {
            const inspected = inspectPromptDraftFromScreen(unwrapped.text, engine);
            if (inspected.state === 'ready' || inspected.state === 'draft' || inspected.state === 'placeholder') {
              return { settled: true, state: inspected.state, reason: null };
            }
            lastReason = inspected.reason || 'ambiguous';
          }
        }
      } catch {
        lastReason = 'read_failed';
      }
    }
    if (polls >= maxPolls || deps.now() >= deadline) {
      return { settled: false, state: 'ambiguous', reason: lastReason };
    }
    deps.sleep(deps.pollMs());
  }
}

export async function cmdForce({ root, roster, member, caller, opts, deps, onLog }) {
  assertWritableRoot(root, 'rotate.force');
  const role = member.role;
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  // 085 S4（D6）：传给 canIntervene 的职位（roster v3.5），使 leader 可介入 supervisor2。
  const callerPosition = caller?.position
    || (Array.isArray(roster?.members) ? roster.members.find((m) => m.role === caller.role || m.name === caller.role)?.position : null)
    || caller.role;
  const targetPosition = member.position || member.role;
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, state, 'force', callerPosition, targetPosition)) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --force（lifecycle=${state ?? 'null'}；D-014 分级介入铁律）`);
  }
  const g = deps.hcGet(member.hcTerm);
  const labels1 = g.error ? {} : (g.labels ?? {});
  const oldNativeId = extractIdFromArgv(member.engine, g.fgArgv)
    ?? (labels1['agent_panel.session_id'] || null)
    ?? (member.nativeId && member.nativeId !== '—' ? member.nativeId : null)
    ?? ((!g.error && member.engine && (g.fgPid || g.pid))
      ? (() => {
          const hit = lookupNativeIdByEngine(member.engine, { pid: g.fgPid, termPid: g.pid, cwd: g.cwd || root, fgArgv: g.fgArgv })?.nativeId;
          return hit && hit !== '?' && hit !== '—' ? hit : null;
        })()
      : null);
  // CLI 显式指定目标引擎/模型/思考等级 → 写入锁 target 字段（与 --prepare 同一权威记录处）
  const target = {};
  if (opts.engine) target.engine = opts.engine;
  if (opts.model) target.model = opts.model;
  if (opts.effort) target.effort = opts.effort;
  const now = deps.now();
  const handoffDirF = ensureHandoffDirs(root, role);
  writeRotateLock(root, role, {
    pid: process.pid,
    startedAt: now,
    phaseStartedAt: now,
    mode: 'force',
    phase: 'preparing',
    retryCount: 0,
    oldNativeId: oldNativeId ?? null,
    hcTerm: member.hcTerm,
    engine: member.engine ?? null,
    ...(Object.keys(target).length ? { target } : {}),
  });
  setHcLifecycle(member.hcTerm, 'rotating');
  onLog(`${role} 强制重生启动`, `lifecycle ${state ?? 'null'} → rotating（mode=force）`);

  // 强停当前任务 + 仅 1 次写作指令（限时，无第二次重启机会）；写作指令经投递员 75s 级可靠投递，
  // 活 TUI 草稿的清行与暂存全部交给投递员闸门（D1：本脚本不再直接发 ctrl+u）。
  deps.hc(['interrupt', member.hcTerm], 15_000);
  // D1（C154 二.2）：--force 不再主动抓屏暂存/清行（不写 .stashed-draft.txt、不发 ctrl+u）；仍保留
  // 有界等待输入框稳定，超时只记原因码后照常投递写作指令——草稿由投递员自己的闸门与暂存机制处理，
  // 重生期暂缓贴回，待 --complete/--cancel/回滚解锁后再无回车还回。
  const forceEngine = member.engine || '';
  const inputReady = waitForceInputBoxReady(deps, member.hcTerm, forceEngine);
  if (!inputReady.settled) {
    onLog('跳过等待输入框就绪', `input_wait_timeout:${inputReady.reason || 'ambiguous'}`);
  }
  const instruct = buildRotateWriteInstruction(role, { mode: 'force', limitMinutes: Math.round(deps.forceWaitMs() / 60000) });
  // 079 S7（D-022）：写作指令改入邮局 system 信经投递员投递（享有暂存保障）；留局时 watchdog/服务端补投。
  // G4：写作指令发生在停旧/切换之前——必须用此刻仍在场的旧引擎与旧终端，不能用未来 target。
  const deliverInstruct = typeof deps?.deliverSystemNowPreferServer === 'function'
    ? deps.deliverSystemNowPreferServer
    : (typeof deps?.deliverSystem === 'function'
      ? (rootArg, roleArg, text, opts) => deps.deliverSystem(buildRotateMailCtx(rootArg, deps), roleArg, text, opts)
      : deliverSystemNowPreferServer);
  // T420 / C258 裁决 2-1：写作指令信显式标 type=rotate_instruct，会话换新时可被精确识别并作废
  // （isRotateSystemLetter 仍按 from=rotate && system=true 放行，不受 type 影响）。
  const instructSent = await deliverInstruct(root, role, instruct, { awaitMs: MAIL_AWAIT_MS(), from: 'rotate', type: 'rotate_instruct', engine: member.engine || null, term: member.hcTerm, sessionScoped: true, boundNativeId: normalizeNativeId(member.nativeId), urgent: true, deps });
  if (!instructSent.ok) onLog('写作指令未即时投递', `信件 ${instructSent.id ?? '?'} 留局（${instructSent.dead ?? 'courier_hold'}），投递员将补投`);

  // 限时等待合格 .pending-handoff.md（可注入时钟/时长；ROTATE_FORCE_WAIT_MS 仅供测试缩短等待）
  const deadline = deps.now() + deps.forceWaitMs();
  let produced = false;
  for (;;) {
    try {
      const qc = validatePendingHandoff(readFileSync(pendingHandoffPath(root, role), 'utf8'));
      if (qc.ok) { produced = true; break; }
    } catch { /* 尚未产出 */ }
    if (deps.now() >= deadline) break;
    deps.sleep(deps.pollMs());
  }
  if (!produced) {
    onLog(`${role} 强制重生超时`, `限时内未产出合格 .pending-handoff.md → 先查可复用主观归档，再硬兜底清洗归档并硬切（不进 rotating_blocked）`);
    // I-090：硬兜底前优先复用 archive/ 内同 old_session_id 近期（15 分钟内）非硬兜底完整主观快照——
    // 剥离 YAML 头与归档索引尾提取原主观正文写回 .pending-handoff.md，避免无谓硬兜底覆盖为空简报。
    try {
      const snap = findRecentSubjectiveArchive(handoffDirF, sessionId8(oldNativeId), deps.now());
      if (snap) {
        const body = extractSubjectiveFromSnapshot(snap.text);
        const qc = body ? validatePendingHandoff(body) : null;
        if (qc?.ok) {
          atomicWriteText(pendingHandoffPath(root, role), body.endsWith('\n') ? body : `${body}\n`);
          produced = true;
          onLog('复用近期完整主观归档', snap.name);
        }
      }
    } catch { /* 复用失败不阻塞：照常硬兜底 */ }
  }

  const lock = readRotateLock(root, role);
  const cliTarget = {};
  if (opts.engine) cliTarget.engine = opts.engine;
  if (opts.model) cliTarget.model = opts.model;
  if (opts.effort) cliTarget.effort = opts.effort;
  const res = await execSurgery({ root, member, lock, hardFallback: !produced, fullAccess: roster.fullAccess ?? true, deps, onLog, target: cliTarget, mode: roster.mode, roster });
  if (res.rolledBack === true) await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
  if (!res.ok) failCli(res.exitCode, `✗ 强制重生手术失败：${res.reason}（锁留 switching 交 watchdog 死锁检测）`);
  console.log(`✓ 强制重生完成：新原生 ID ${res.newNativeId}${produced ? '（主观交接已吸收）' : '（硬兜底，新会话补写 LATEST.md 后 --complete）'}`);
  return 0;
}

export async function cmdCancel({ root, roster, member, caller, deps, onLog }) {
  assertWritableRoot(root, 'rotate.cancel');
  const role = member.role;
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  // 085 S4（D6）：同 --force，按职位比对介入权限。
  const callerPosition = caller?.position
    || (Array.isArray(roster?.members) ? roster.members.find((m) => m.role === caller.role || m.name === caller.role)?.position : null)
    || caller.role;
  const targetPosition = member.position || member.role;
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, state, 'cancel', callerPosition, targetPosition)) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --cancel（lifecycle=${state ?? 'null'}；D-014 分级介入铁律）`);
  }
  if (!state) failCli(5, `✗ ${role} 当前无进行中的新生（无标签亦无锁）`);
  setHcLifecycle(member.hcTerm, '');
  deleteRotateLock(root, role);
  try { unlinkSync(pendingHandoffPath(root, role)); } catch { /* 无草稿 */ }
  const flush = flushInboxQueue(root, role, member.hcTerm, { onLog });
  // I-134：撤回即作废未读的写作/接棒通知，避免旧提示在下一班被误读。
  const rotateExpired = expirePendingRotateMail(root, role, 'rotate_cancelled');
  if (rotateExpired.expired.length > 0) onLog('作废未读新生通知', `${rotateExpired.expired.length} 封（rotate_cancelled）`);
  console.log(`✓ ${role} 新生已取消（标签清除、锁与草稿删除、旧信箱迁移 ${flush.flushed} 封入邮局并已唤醒投递员${flush.corrupt ? `，坏信留置 ${flush.corrupt}` : ''}${rotateExpired.expired.length ? `；作废未读新生通知 ${rotateExpired.expired.length} 封` : ''}）`);
  // 阶段 059：解标冲刷完毕 ⇒ 无回车还回暂存的 PTY 未发草稿（失败保留暂存，绝不阻塞退出码 0）
  await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
  return 0;
}

// ---------- I-030 归档检索（只读；无需锁/无需 hc 终端/不限制调用身份） ----------

const SEARCH_SNIPPET_MAX = 160; // 契约：精简片段 ≤160 字，恒不整篇加载归档正文
const SEARCH_DEFAULT_LIMIT = 20;

function escapeRegExp(s) {
  return String(s).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/** 命中行精简片段：压缩连续空白后围绕首个命中取 ≤160 字窗口（截断时以 … 占位，总长恒 ≤160）。 */
function searchSnippet(lineText, re) {
  const s = String(lineText ?? '').replace(/\s+/g, ' ').trim();
  const m = re.exec(s);
  const idx = m ? m.index : 0;
  if (s.length <= SEARCH_SNIPPET_MAX) return s;
  const start = Math.max(0, Math.min(Math.max(0, idx - 20), s.length - SEARCH_SNIPPET_MAX));
  let out = s.slice(start, start + SEARCH_SNIPPET_MAX);
  if (start > 0) out = `…${out.slice(1)}`;
  if (start + SEARCH_SNIPPET_MAX < s.length) out = `${out.slice(0, -1)}…`;
  return out;
}

/**
 * 只读归档检索：倒序扫 archive/INDEX.md 与 archive/*.md（INDEX 优先，其余按文件名降序=最新在前，
 * 文件内自底部向上），仅返回命中文件名、行号与 ≤160 字精简片段；命中数达 limit 即停（永不整篇输出正文）。
 * 返回 hits: [{ file, line, snippet }]。
 */
export function searchArchive(root, role, keyword, opts = {}) {
  const limit = Math.max(1, Math.min(Number(opts.limit) || SEARCH_DEFAULT_LIMIT, 200));
  const hits = [];
  let archiveDir;
  try {
    archiveDir = join(getHandoffDir(root, role), 'archive');
  } catch {
    return { keyword: String(keyword ?? ''), limit, hits };
  }
  const re = new RegExp(escapeRegExp(keyword), 'i');
  const scanFile = (filePath) => {
    if (hits.length >= limit) return;
    let text;
    try { text = readFileSync(filePath, 'utf8'); } catch { return; }
    const lines = text.split('\n');
    for (let i = lines.length - 1; i >= 0 && hits.length < limit; i--) {
      if (!re.test(lines[i])) continue;
      hits.push({ file: basename(filePath), line: i + 1, snippet: searchSnippet(lines[i], re) });
    }
  };
  scanFile(join(archiveDir, 'INDEX.md'));
  let names = [];
  try {
    names = readdirSync(archiveDir).filter((f) => f.endsWith('.md') && f !== 'INDEX.md').sort().reverse();
  } catch { /* archive 不存在 = 零命中 */ }
  for (const f of names) {
    if (hits.length >= limit) break;
    scanFile(join(archiveDir, f));
  }
  return { keyword: String(keyword ?? ''), limit, hits };
}

// ---------- CLI 入口 ----------

const IS_ROTATE_CLI = (() => {
  try { return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url); }
  catch { return false; }
})();

if (IS_ROTATE_CLI) {
  assertNotInSubcli('rotate.mjs');
  const args = process.argv.slice(2);
  const opts = { inline: false, hardFallback: false, detachedWorker: false, json: false };
  const pos = [];
  let projectRoot = null;
  let actionFlag = null;
  let searchKeyword = null;
  let searchLimit = SEARCH_DEFAULT_LIMIT;
  const CLI_VALUE_RE = /^[A-Za-z0-9._:/@-]{1,128}$/; // --engine/--model/--effort 值严格校验（防命令注入）
  // I-215：--engine 可选清单由 engines.json 席位能力动态生成（含 omp / opencode 等），不再写死五家。
  const CLI_ENGINE_CHOICES = cliEngineChoices();
  const ACTIONS = { '--prepare': 'prepare', '--exec': 'exec', '--complete': 'complete', '--force': 'force', '--cancel': 'cancel', '--adopt': 'adopt' };
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '--help' || a === '-h') {
      console.log(`用法：node scripts/rotate.mjs <职位> [--prepare|--exec|--complete|--force|--cancel] [--engine <${CLI_ENGINE_CHOICES.join('|')}>] [--model <id>] [--effort <level>] [--project-root <目录>] [--inline] [--hard-fallback]`);
      console.log('      node scripts/rotate.mjs <职位> --adopt [--project-root <目录>]   # 捕获失败后人工收尾（I-111，仅宿主机 human）');
      console.log('      node scripts/rotate.mjs <职位> --search <关键词> [--limit N] [--json] [--project-root <目录>]   # 只读归档检索');
      process.exit(0);
    }
    if (ACTIONS[a]) { actionFlag = a; continue; }
    if (a === '--project-root') {
      if (i + 1 >= args.length) failCli(2, '--project-root 缺少路径');
      projectRoot = args[++i];
      continue;
    }
    if (a === '--engine' || a === '--model' || a === '--effort') {
      if (i + 1 >= args.length || args[i + 1].startsWith('--')) failCli(2, `${a} 缺少值`);
      const v = args[++i];
      if (!CLI_VALUE_RE.test(v)) failCli(2, `${a} 值非法（须匹配 ${CLI_VALUE_RE.toString()}）`);
      if (a === '--engine' && !CLI_ENGINE_CHOICES.includes(v)) failCli(2, `--engine 仅支持 ${CLI_ENGINE_CHOICES.join('|')}（收到: ${v}）`);
      opts[a.slice(2)] = v;
      continue;
    }
    if (a === '--search') {
      if (i + 1 >= args.length || args[i + 1].startsWith('--')) failCli(2, '--search 缺少关键词');
      searchKeyword = String(args[++i]).slice(0, 128);
      continue;
    }
    if (a === '--limit') {
      const n = Number(args[++i]);
      if (!Number.isInteger(n) || n < 1 || n > 200) failCli(2, '--limit 须为 1..200 整数');
      searchLimit = n;
      continue;
    }
    if (a === '--json') { opts.json = true; continue; }
    if (a === '--inline') { opts.inline = true; continue; }
    if (a === '--hard-fallback') { opts.hardFallback = true; continue; }
    if (a === '--detached-worker') { opts.detachedWorker = true; continue; }
    if (a.startsWith('--')) failCli(2, `未知选项 "${a}"`);
    pos.push(a);
  }
  const role = pos[0];
  let action = actionFlag;
  if (opts.detachedWorker && !action) action = '--exec'; // --exec 脱离拉起的后台手术进程：动作隐含 exec
  if (searchKeyword !== null) {
    // 只读检索：在 resolveContext/resolveCallerIdentity 之前分流（不限制调用身份、无需 hc 终端与锁）
    if (actionFlag) failCli(2, '--search 为只读检索，不能与 --prepare/--exec/--complete/--force/--cancel 组合');
    if (!role) failCli(2, '用法：node scripts/rotate.mjs <职位> --search <关键词> [--limit N] [--json] [--project-root <目录>]');
    const sroot = findProjectRoot(projectRoot);
    if (!sroot || !existsSync(join(sroot, 'ledger', 'roster.md'))) {
      failCli(3, '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
    }
    const result = searchArchive(sroot, role, searchKeyword, { limit: searchLimit });
    if (opts.json) {
      // 稳定 JSON 结构（S5 集成断言「命中与片段截断 ≤160」）：{ keyword, limit, hits: [{ file, line, snippet }] }
      console.log(JSON.stringify({ keyword: result.keyword, limit: result.limit, hits: result.hits }, null, 2));
    } else if (!result.hits.length) {
      console.log(`（archive 无命中：${searchKeyword}）`);
    } else {
      for (const h of result.hits) console.log(`${h.file}:${h.line}: ${h.snippet}`);
      console.log(`（共 ${result.hits.length} 条命中，倒序=最新在前；恒不整篇加载归档正文）`);
    }
    process.exit(0);
  }
  if (!role || !action) {
    failCli(2, `用法：node scripts/rotate.mjs <职位> [--prepare|--exec|--complete|--force|--cancel] [--project-root <目录>]（收到: ${args.join(' ') || '（空）'}）`);
  }
  opts.action = ACTIONS[action];

  const { root, roster, member } = resolveContext({ role, projectRoot });
  cliLogCtx = { root, role };
  const caller = await resolveCallerIdentity(roster);
  const deps = buildDefaultDeps();
  // I-090：手术全程（含 --detached-worker 后台进程，stdio:'ignore' 无控制台留痕）同步落盘
  // work/handoffs/<role>/rotate.log（带上限截尾，appendRotateLog 异常静默绝不阻塞）。
  const onLog = (name, detail) => {
    console.log(`· ${name}: ${detail}`);
    appendRotateLog(root, role, name, detail);
  };

  let rc = 0;
  if (opts.action === 'prepare') rc = await cmdPrepare({ root, roster, member, caller, opts, deps, onLog });
  else if (opts.action === 'exec') rc = await cmdExec({ root, roster, member, caller, opts, deps, onLog });
  else if (opts.action === 'complete') rc = await cmdComplete({ root, roster, member, caller, deps, onLog });
  else if (opts.action === 'adopt') rc = await cmdAdopt({ root, roster, member, caller, deps, onLog });
  else if (opts.action === 'force') rc = await cmdForce({ root, roster, member, caller, opts, deps, onLog });
  else rc = await cmdCancel({ root, roster, member, caller, deps, onLog });
  process.exit(rc);
}
