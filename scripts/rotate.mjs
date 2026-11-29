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
//   （--prepare/--exec/--force 可选指定目标：--engine <claude|codex|agy|pi|kimi> --model <id> --effort <level>；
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
//   覆盖（默认全局配置 prepareTimeoutMin*60000）。

import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, readlinkSync, readdirSync, readSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';
import { request as httpRequest } from 'node:http';
import { dirname, join, basename } from 'node:path';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, parseRoster } from './roster.mjs';
import { hc, hcGet, resolveFromProcAncestry, stripAnsi } from './hc.mjs';
import { buildModelEffortArgs, expandTilde, extractIdFromArgv, extractSessionRuntimeConfig, getEngineSpec, isPidAlive, listEngineSessionIds, lookupNativeIdByEngine, measureSessionStorage, nativeFileExists, nativeProcessAlive, readProcEnvVar, stripModelEffortArgs } from './engines.mjs';
import { clearTerminalDraft, captureAndClearTerminalDraft, readStashedDraft, clearStashedDraft, pasteTextNoEnter, PTY_SEND_TIMEOUT_MS, STASHED_DRAFT_FILENAME } from './pty-lock.mjs';
import { readRotateSettings } from './rotate-config.mjs';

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
/** I-090 rotate.log 截尾阈值：超过 262144 字节（256 KiB）原地保留尾部 131072 字节（128 KiB）。 */
const ROTATE_LOG_MAX_BYTES = 262_144;
/** I-090 rotate.log 截尾保留的尾部字节数。 */
const ROTATE_LOG_TAIL_BYTES = 131_072;
/** I-090：上一班自写主观热记忆的归档标记（assembleHandoffMarkdown 非硬兜底正文固定首行）。 */
const SUBJECTIVE_ARCHIVE_MARKER = '<!-- 以下为上一班会话自写的主观热记忆';

const NOW_MS = () => (process.env.ROTATE_NOW_MS ? Number(process.env.ROTATE_NOW_MS) : Date.now());
const POLL_MS = () => (Number(process.env.ROTATE_POLL_MS) || 400);
const sleep = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };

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
  const next = { ...(readRotateLock(root, role) || {}), ...patch };
  atomicWriteText(join(getHandoffDir(root, role), ROTATE_LOCK_FILENAME), `${JSON.stringify(next, null, 2)}\n`);
  return next;
}

function deleteRotateLock(root, role) {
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

/** 兜底定位旧 JSONL（measureSessionStorage 未命中时按 engines.json sessionStore 约定扫描，只读）。 */
function fallbackTranscriptPath(engine, nativeId) {
  if (!nativeId || nativeId === '?' || nativeId === '—') return null;
  const store = getEngineSpec(engine)?.sessionStore;
  if (!store) return null;
  try {
    if (engine === 'agy') {
      const root = dirname(expandTilde(store.conversationsDir));
      const f = join(root, 'brain', nativeId, '.system_generated', 'logs', 'transcript_full.jsonl');
      return existsSync(f) ? f : null;
    }
    if (store.type === 'claudeJson') {
      const pdir = expandTilde(store.projectsDir);
      if (!existsSync(pdir)) return null;
      for (const proj of readdirSync(pdir)) {
        const f = join(pdir, proj, `${nativeId}.jsonl`);
        if (existsSync(f)) return f;
      }
      return null;
    }
    if (store.type === 'codexRollout' || store.type === 'piSessions') {
      const collect = (d, out) => {
        let es;
        try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
        for (const e of es) {
          const full = join(d, e.name);
          if (e.isDirectory()) collect(full, out);
          else if (e.name.endsWith('.jsonl')) out.push(full);
        }
      };
      const files = [];
      collect(expandTilde(store.sessionsDir), files);
      const hit = files
        .filter((f) => f.includes(nativeId))
        .map((f) => ({ f, m: statSync(f).mtimeMs }))
        .sort((a, b) => b.m - a.m);
      return hit[0]?.f ?? null;
    }
    if (store.type === 'kimiWire') {
      // sessions/<wd_*>/<session>/agents/main/wire.jsonl：路径含 nativeId（兼容 session_<uuid> 与裸 uuid）取最近一份
      const sroot = expandTilde(store.sessionsDir);
      if (!existsSync(sroot)) return null;
      const files = [];
      const collect = (d, depth) => {
        let es;
        try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
        for (const e of es) {
          const full = join(d, e.name);
          if (e.isDirectory() && depth < 4) collect(full, depth + 1);
          else if (e.isFile() && e.name === 'wire.jsonl' && full.includes(nativeId)) files.push(full);
        }
      };
      collect(sroot, 0);
      const hit = files
        .map((f) => ({ f, m: statSync(f).mtimeMs }))
        .sort((a, b) => b.m - a.m);
      return hit[0]?.f ?? null;
    }
  } catch { /* 只读兜底失败不阻塞 */ }
  return null;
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
      `上一班未在限时内产出合格 \`.pending-handoff.md\`，本节由脚本按客观事实代笔；**请先阅读清洗稿 archive/ 内本轮 transcript，补写本文件的主观段落，再执行 node ${shellSingleQuote(fileURLToPath(import.meta.url))} ${opts.role} --complete**。`,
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
 * FIFO 冲刷 work/handoffs/<role>/.inbox/*.json（文件名 <ts>-<seq>-<fromRole>.json，字典序即时序）。
 * 每封 { ts, from, to, signed, rawType }，投递 signed 到 term（默认 hc send；opts.deliver 可注入）。
 * 投递失败即停（保持 FIFO 零丢信，遗留文件交 watchdog 下轮补发）；坏信改名 .corrupt 让路。
 * 返回 { flushed, failed, corrupt, remaining }。
 */
export function flushInboxQueue(root, role, term, opts = {}) {
  const inbox = join(getHandoffDir(root, role), '.inbox');
  const deliver = opts.deliver ?? ((t, text) => hc(['send', t, text], 30_000));
  const onLog = opts.onLog ?? (() => {});
  let flushed = 0;
  let failed = 0;
  let corrupt = 0;
  let names = [];
  try {
    names = readdirSync(inbox).filter((f) => f.endsWith('.json') && !f.startsWith('.')).sort();
  } catch { /* 目录不存在视为空 */ }
  for (const name of names) {
    let text = null;
    try {
      const j = JSON.parse(readFileSync(join(inbox, name), 'utf8'));
      if (typeof j.signed === 'string' && j.signed.trim()) text = j.signed;
    } catch { /* 坏信 */ }
    if (text === null) {
      try { renameSync(join(inbox, name), join(inbox, `${name}.corrupt`)); } catch { /* ignore */ }
      corrupt++;
      onLog(`.inbox 坏信让路`, name);
      continue;
    }
    const r = deliver(term, text);
    const ok = r && typeof r === 'object' ? r.status === 0 : Boolean(r);
    if (!ok) {
      failed++;
      onLog('.inbox 投递失败，FIFO 停冲（零丢信）', `${name} → ${term}`);
      break;
    }
    try { unlinkSync(join(inbox, name)); } catch { /* ignore */ }
    flushed++;
    onLog('.inbox 冲刷投递', `${name} → ${term}`);
  }
  let remaining = 0;
  try { remaining = readdirSync(inbox).filter((f) => f.endsWith('.json') && !f.startsWith('.')).length; } catch { /* ignore */ }
  return { flushed, failed, corrupt, remaining };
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

// 会话参数形状（与 engines.json resumeCmd 保持一致：codex 为 resume 子命令 + 位置 id，其余为旗标 + 值）。
const SESSION_ARG_SHAPES = Object.freeze({
  claude: { kind: 'flag', flag: '--resume' },
  agy: { kind: 'flag', flag: '--conversation' },
  zcode: { kind: 'flag', flag: '--resume' },
  pi: { kind: 'flag', flag: '--session' },
  kimi: { kind: 'flag', flag: '--session' },
  codex: { kind: 'subcommand', word: 'resume' },
});

// 已知会话旗标全集（剥离从宽：任何引擎的旧会话参数都不许带进全新会话；-S 为 kimi --session 短旗标）。
const ALL_SESSION_FLAGS = Object.freeze(['--conversation', '--resume', '--session', '--session-id', '-S', '-r']);

/** 从 argv 词符中剥离旧原生会话参数（旗标=值／旗标 值／codex resume <id> 三种形状全剥）。 */
export function stripSessionArgs(engine, tokens) {
  const toks = tokens.map(String);
  const out = [];
  const shape = SESSION_ARG_SHAPES[engine] ?? null;
  // codex resume 子命令后可能夹带全局旗标（其中这些旗标带值，需连值跳过；对齐 sessions.rs 扫描逻辑）
  const CODEX_VALUE_FLAGS = new Set(['-m', '--model', '-c', '--config', '-p', '--profile', '-s', '--sandbox', '-a', '--ask-for-approval', '-C', '--cd']);
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i];
    const flagHit = ALL_SESSION_FLAGS.find((f) => tok === f || tok.startsWith(`${f}=`));
    if (flagHit) {
      if (tok === flagHit) i++; // 旗标与值分离：连旧 id 一起剥除
      continue;
    }
    if (tok === 'resume' && shape?.kind === 'subcommand') {
      // codex：剥 'resume' 子命令词与其后首个裸词符（旧 id）；其间旗标（含值）原样保留（保住 --dangerously-bypass 等全权限参数）
      let j = i + 1;
      let droppedId = false;
      while (j < toks.length) {
        const t2 = toks[j];
        if (t2.startsWith('-')) {
          out.push(t2);
          j++;
          if (CODEX_VALUE_FLAGS.has(t2) && j < toks.length) { out.push(toks[j]); j++; }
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

/** 全新会话的会话参数词符（回写 run-session.sh 用；形状与 engines.json resumeCmd 一致）。 */
export function sessionArgsFor(engine, nativeId) {
  const shape = SESSION_ARG_SHAPES[engine] ?? { kind: 'flag', flag: '--resume' };
  return shape.kind === 'subcommand' ? [shape.word, String(nativeId)] : [shape.flag, String(nativeId)];
}

/** 推导全新宿主启动命令：优先使用 engines.json 权威 resumeCmd 剥离会话参数（按 fullAccess 选档，
 *  避免 zcode 等进程篡改 /proc/<pid>/cmdline process.title 为不可执行别名如 zcode-cli）；
 *  仅当未知引擎无 resumeCmd 模板时回退旧 fgArgv 剥参。 */
function freshLaunchCommand(engine, fgArgv, fullAccess) {
  const tpl = getEngineSpec(engine)?.resumeCmd;
  const raw = (fullAccess ? tpl?.fullAccess : tpl?.standard) || tpl?.standard || null;
  if (raw) {
    const cmdToks = stripModelEffortArgs(engine, stripSessionArgs(engine, raw.split(/\s+/))).filter(Boolean);
    if (cmdToks.length) return cmdToks.map(shellSingleQuote).join(' ');
  }
  const toks = stripModelEffortArgs(engine, stripSessionArgs(engine, String(fgArgv ?? '').trim().split(/\s+/).filter(Boolean)));
  const kept = toks.filter(Boolean);
  return kept.length ? kept.map(shellSingleQuote).join(' ') : null;
}

/** 识别隔离实例 run-session.sh（对齐 revive.resolveIsolatedReviveCommand 的标签来源，本地最小实现防循环依赖）。 */
function resolveInstanceScript(labels, fgArgv) {
  const instDir = typeof labels?.['agent_panel.instance_dir'] === 'string' ? labels['agent_panel.instance_dir'].trim() : '';
  if (instDir) {
    const scriptPath = join(instDir, 'run-session.sh');
    if (existsSync(scriptPath)) return { scriptPath, instanceDir: instDir };
  }
  const m = /(\/[^\s'"]+run-session\.sh)\b/.exec(String(fgArgv ?? ''));
  if (m && existsSync(m[1])) return { scriptPath: m[1], instanceDir: dirname(m[1]) };
  return null;
}

/**
 * 重写 run-session.sh 的 exec 行：剥离旧会话参数与旧模型/思考参数；newId 非空时写入新 --conversation/--resume；
 * extraArgs 非空时追加新模型/思考参数（按原 Agent 重生注入继承 model/effort 的唯一改写点，两次调用传同一
 * extraArgs 保幂等）。隔离目录 instance_dir 原位不改名（D-014 铁律）；env export 行零改动（保留全部隔离环境）。
 */
function rewriteRunSessionScript(engine, scriptPath, newId, extraArgs = []) {
  const text = readFileSync(scriptPath, 'utf8');
  const lines = text.split('\n');
  let idx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (/^exec\s+/.test(lines[i])) { idx = i; break; }
  }
  if (idx < 0) return { ok: false, reason: 'run-session.sh 无 exec 行' };
  const toks = stripModelEffortArgs(engine, stripSessionArgs(engine, shellSplit(lines[idx].slice(5)).filter(Boolean))).filter(Boolean);
  const finalToks = newId ? [...toks, ...sessionArgsFor(engine, newId)] : toks;
  const withExtra = extraArgs.length ? [...finalToks, ...extraArgs.map(String)] : finalToks;
  if (!withExtra.length) return { ok: false, reason: 'exec 行剥参会话参数后为空' };
  lines[idx] = `exec ${withExtra.map(shellSingleQuote).join(' ')}`;
  atomicWriteText(scriptPath, lines.join('\n'));
  return { ok: true };
}

/** 原子回写 roster.md 第 4 列（原生会话id），严格跳过 HTML 注释块。 */
export function updateRosterNativeId(root, role, newNativeId, onLog = () => {}) {
  try {
    const rp = join(root, 'ledger', 'roster.md');
    const rs = readFileSync(rp, 'utf8');
    const escaped = String(role).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const rowRe = new RegExp(`^(\\|\\s*${escaped}\\s*\\|[^|]*\\|[^|]*\\|)[^|]*(\\|)`);
    let inComment = false;
    let matched = false;
    const outLines = rs.split('\n').map((line) => {
      let wasInComment = inComment;
      if (line.includes('<!--')) {
        wasInComment = true;
        if (!line.includes('-->')) inComment = true;
      }
      if (inComment && line.includes('-->')) inComment = false;
      if (wasInComment || matched) return line;
      if (rowRe.test(line)) {
        matched = true;
        return line.replace(rowRe, `$1 ${newNativeId} $2`);
      }
      return line;
    });
    if (!matched) {
      onLog(`${role} roster 第 4 列回写未命中`, '未找到非注释目标行');
      return false;
    }
    atomicWriteText(rp, outLines.join('\n'));
    onLog(`${role} roster 第 4 列回写`, `原生会话id → ${String(newNativeId).slice(0, 12)}…`);
    return true;
  } catch (e) {
    onLog(`${role} roster 第 4 列回写失败`, e.message);
    return false;
  }
}

/**
 * 原子回写 roster.md 第 2 & 4 列（引擎 + 原生会话id；换指定 Agent 重生专用），严格跳过 HTML 注释块；
 * 与 updateRosterNativeId 同构（列捕获 | 职位 | 引擎 | hc终端 | 原生会话id |…），旧函数保留不动（stage021 依赖）。
 */
export function updateRosterEngineAndNativeId(root, role, targetEngine, newNativeId, onLog = () => {}) {
  try {
    const rp = join(root, 'ledger', 'roster.md');
    const rs = readFileSync(rp, 'utf8');
    const escaped = String(role).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const engineOk = /^[A-Za-z][A-Za-z0-9._-]*$/.test(String(targetEngine ?? ''));
    const idOk = /^[A-Za-z0-9._-]+$/.test(String(newNativeId ?? ''));
    if (!engineOk || !idOk) throw new Error(`非法引擎或会话 id（防列注入）：engine=${targetEngine} id=${String(newNativeId).slice(0, 12)}`);
    const rowRe = new RegExp(`^(\\|\\s*${escaped}\\s*\\|)[^|]*(\\|[^|]*\\|)[^|]*(\\|)`);
    let inComment = false;
    let matched = false;
    const outLines = rs.split('\n').map((line) => {
      let wasInComment = inComment;
      if (line.includes('<!--')) {
        wasInComment = true;
        if (!line.includes('-->')) inComment = true;
      }
      if (inComment && line.includes('-->')) inComment = false;
      if (wasInComment || matched) return line;
      if (rowRe.test(line)) {
        matched = true;
        return line.replace(rowRe, `$1 ${targetEngine} $2 ${newNativeId} $3`);
      }
      return line;
    });
    if (!matched) {
      onLog(`${role} roster 第 2/4 列回写未命中`, '未找到非注释目标行');
      return false;
    }
    atomicWriteText(rp, outLines.join('\n'));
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
export const SHELL_RESET_PRINTF_ARG = '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h';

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
 *     ROTATE_DISABLE_PTY_WRITE=1 跳过写入）；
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
  const testHarness = Boolean(process.env.HC_BIN);
  let acted = false;
  try {
    if (injectedWritePty) {
      if (process.env.ROTATE_DISABLE_PTY_WRITE !== '1') {
        injectedWritePty(pid, SHELL_PTY_RESET_SEQ);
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

/** 默认副作用集：全部可经 deps 注入替换（测试不碰真实进程/终端）。 */
function buildDefaultDeps() {
  return {
    hc,
    hcGet,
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
    signalPid: defaultSignalPid,
    isPidAlive: (pid, procRoot) => isPidAlive(pid, procRoot ?? '/proc'),
    listEngineSessionIds: null, // I-086：跨引擎既有会话 ID 快照实现（默认走 engines.mjs 同名导出；单测可注入）
    nativeFileExists: null, // I-088：门禁②新会话盘上存在性（默认走 engines.mjs 同名导出；单测可注入）
    nativeProcessAlive: null, // I-088：门禁④老原生进程退出判定（默认走 engines.mjs 同名导出；单测可注入）
    deleteOldSession: null, // I-088：老原生会话删除实现（默认走 deleteOldNativeSessionViaPanel；单测可注入）
    stopEngine: null, // 完全自定义停旧实现（默认走 interrupt+signal 梯度）
    deliverInbox: null, // 自定义 .inbox 投递
    rollbackOldSession: null, // I-060：自定义回滚实现（默认 spawnSync 同目录 revive.mjs；显式 false 禁用回滚）
    notifyRollback: null, // I-060：回滚成功通知钩子（默认无操作，不得抛错阻塞）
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
 *  只接受全新诞生的 ID，绝不误抓历史旧会话。 */
function captureNewNativeId(deps, term, engine, oldNativeId, cwd, onLog, excludeIds = null) {
  const deadline = deps.now() + deps.newIdTimeoutMs();
  for (;;) {
    const g = deps.hcGet(term);
    if (!g.error) {
      let id = extractIdFromArgv(engine, g.fgArgv);
      if (!id && g.fgPid) {
        const look = lookupNativeIdByEngine(engine, { pid: g.fgPid, cwd: g.cwd || cwd, fgArgv: g.fgArgv });
        id = look?.nativeId;
      }
      if (id && id !== '?' && id !== '—' && id !== oldNativeId && !excludeIds?.has(id)) return { ok: true, id };
      if (id && excludeIds?.has(id)) onLog('跳过目标引擎既有旧会话 ID', `${String(id).slice(0, 12)}…（I-086 跨引擎快照排除）`);
    }
    if (deps.now() >= deadline) return { ok: false, reason: '捕获新原生 ID 超时' };
    onLog('等待新原生 ID', '轮询中');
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

/** 接棒首句（指明读取三件套、核对 Git 漂移、大字喊话、执行 --complete）。 */
function buildFirstSentence(role, root, oldId8, hardFallback, transcriptFile) {
  // 脚本路径用自身绝对路径 + 单引号：目标项目布局可能是 <root>/scripts/ 或工具箱的 repo/scripts/，
  // 且项目根可能含空格或中文——与写死布局解耦。
  const selfPath = shellSingleQuote(fileURLToPath(import.meta.url));
  const rootQ = shellSingleQuote(root);
  const lines = [
    `[会话新生] 你刚经历会话新生（原会话 ${oldId8} 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：`,
    `1. 读取 AGENTS.md 与 ledger/tasks.md（含当前任务指针）；`,
    `2. 读取 work/handoffs/${role}/LATEST.md（YAML 头含 Git 漂移锚点，请用 git status/diff 核对现状是否漂移）；`,
    `3. 向对话窗输出大字喊话：# ✅ 会话新生完成，已接棒就绪；`,
    `4. 执行 node ${selfPath} ${role} --project-root ${rootQ} --complete 完成解标与信箱冲刷。`,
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

/**
 * 手术主体：质检通过的 .pending-handoff.md + 旧会话上下文 → 原壳换新原生 ID。
 * 时序（契约）：锁切 switching → 采集 Git/清洗归档/拼装落盘（绝不动进程）→ 删草稿 → 停旧 →
 * 清草稿 → 隔离脚本（剥参不改名）/宿主默认命令拉新 → 等前台 → 发首句 → 捕获新 ID →
 * 回写 roster 第 4 列 / run-session.sh / hc 标签 / LATEST YAML → 锁切 awaiting_new。
 * fullAccess：roster.full_access 透传（S2 做法 2），仅影响非隔离实例的宿主默认启动命令模板档位。
 * target：{ engine?, model?, effort? } 显式覆写（优先于 lock.target）。双模式（阶段 042 · I-029）：
 *   - 按原 Agent 重生（!target.engine || target.engine === origEngine）：保留原 run-session.sh 全部
 *     export 与隔离标签（零修改环境变量与隔离目录）；未显式指定 model/effort 时经 extractSessionRuntimeConfig
 *     只读继承原会话运行时配置，剥离旧模型/思考参后按 buildModelEffortArgs 注入新参启动；
 *   - 换指定 Agent 重生（target.engine ≠ origEngine）：校验 getEngineSpec 存在；忽略旧隔离壳直接
 *     freshLaunchCommand(targetEngine)；按 targetEngine 捕获新 ID；updateRosterEngineAndNativeId 原子回写
 *     roster 第 2 & 4 列；清旧 4 个 agent_panel.* 隔离标签后设新 agent/session_id；LATEST YAML 头记
 *     engine: <targetEngine> 与 previous_engine: <origEngine>。
 * 任何进程级失败返回 { ok:false, exitCode:7 }（锁留 switching 交 watchdog 死锁检测）。
 */
function execSurgery({ root, member, lock, hardFallback, fullAccess = true, deps, onLog, target }) {
  const role = member.role;
  const term = lock.hcTerm || member.hcTerm;
  const engine = member.engine || lock.engine || 'claude';
  const oldNativeId = lock.oldNativeId || null;
  const oldId8 = sessionId8(oldNativeId);
  // —— 目标解析（任何落盘/停旧之前：换指定 Agent 先校验引擎存在，fail-fast 不留半成品归档）——
  const lockTarget = lock && typeof lock.target === 'object' && lock.target ? lock.target : {};
  const targetSpec = { ...lockTarget, ...(target && typeof target === 'object' ? target : {}) };
  const crossEngine = Boolean(targetSpec.engine && targetSpec.engine !== engine);
  const launchEngine = crossEngine ? targetSpec.engine : engine;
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
    ? (deps.listEngineSessionIds ?? listEngineSessionIds)(launchEngine, { cwd: g0.cwd || root })
    : null;
  const git = collectGitInfo(root);
  const storage = safeMeasureStorage(engine, {
    nativeId: oldNativeId,
    cwd: g0.cwd || member.home || root,
    fgPid: g0.fgPid,
  });
  let jsonlPath = storage?.jsonlPath ?? null;
  if (!jsonlPath) jsonlPath = fallbackTranscriptPath(engine, oldNativeId);
  // 模型/思考等级：显式 target 优先；按原 Agent 重生时缺失字段经 extractSessionRuntimeConfig 只读继承
  let extraArgs = [];
  {
    let model = targetSpec.model || null;
    let effort = targetSpec.effort || null;
    if (!crossEngine && (!model || !effort)) {
      const inherited = extractSessionRuntimeConfig(engine, {
        fgArgv: g0.fgArgv,
        fgPid: g0.fgPid,
        jsonlPath,
      });
      if (!model && inherited?.model) model = inherited.model;
      if (!effort && inherited?.effort) effort = inherited.effort;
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

  // —— 停旧 → 清草稿 → 起新 ——
  const stop = deps.stopEngine
    ? deps.stopEngine(term, g0.fgPid)
    : stopOldForeground(deps, term, g0.fgPid, g0.pid, onLog);
  if (!stop.ok) {
    onLog('停旧失败', stop.reason);
    return { ok: false, exitCode: 7, reason: stop.reason };
  }

  const g1 = deps.hcGet(term);
  // 换指定 Agent 重生：忽略旧隔离壳（旧 run-session.sh 是原引擎的，不重写不重跑），直接走宿主 freshLaunchCommand
  const iso1 = crossEngine ? null : resolveInstanceScript(g1.labels, g1.fgArgv);
  let launchCmd;
  if (iso1) {
    // 隔离实例：先剥参重写 run-session.sh（目录名不变、env 行零触碰），再经原壳 shell 重跑（保留全部 env）
    const rw = rewriteRunSessionScript(engine, iso1.scriptPath, null, extraArgs);
    if (!rw.ok) {
      onLog('隔离脚本剥参失败', rw.reason);
      return { ok: false, exitCode: 7, reason: rw.reason };
    }
    launchCmd = `bash ${shellSingleQuote(iso1.scriptPath)}`;
  } else {
    // 宿主默认：停旧后前台已是 shell；跨引擎用目标引擎 resumeCmd 模板，原引擎从停旧前 fgArgv 剥参推导
    const baseCmd = crossEngine
      ? freshLaunchCommand(launchEngine, null, fullAccess)
      : freshLaunchCommand(engine, g0.fgArgv, fullAccess);
    if (!baseCmd) {
      onLog('无可用全新启动命令', `引擎 ${launchEngine} 无 fgArgv 且无 resumeCmd 模板`);
      return { ok: false, exitCode: 7, reason: '无可用全新启动命令' };
    }
    launchCmd = extraArgs.length ? `${baseCmd} ${extraArgs.map(shellSingleQuote).join(' ')}` : baseCmd;
  }
  // I-059/I-060/I-090：launchAndWait = hcGet 终端 → resetShellPty 彻底复位（I-059）→ clearTerminalDraft
  // 发 hc keys ctrl+c 秒破 herdr-core draft_wait=60s 草稿锁（shell 模式；shellPid:null 不重复复位）→
  // 发启动命令（75s > draft_wait 60s）→ 等前台。
  const launchAndWait = () => {
    const gCur = deps.hcGet(term);
    resetShellPty(gCur?.pid, deps);
    clearTerminalDraft(term, { mode: 'shell', shellPid: null, deps });
    return deps.hc(['send', term, wrapShellResetCommand(` ${launchCmd}`)], PTY_SEND_TIMEOUT_MS);
  };
  const sent = launchAndWait();
  // I-090：首发失败不再直接 fail-fast（旧病灶：腿在空 bash 晾死）——流入既有 I-060 二次复位重试与
  // 保底回滚（回滚仅在 oldNativeId && deps.rollbackOldSession !== false 时执行）；终端失联类硬故障
  // 由后续 hcGet/isConfirmedIdleShell 门禁兜住，不会向活 TUI 灌命令。
  let fgReady;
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

  // —— 接棒首句 ——
  const firstSentence = buildFirstSentence(role, root, oldId8, hardFallback, cleaned === null ? null : transcriptFile);
  const sent2 = deps.hc(['send', term, firstSentence], 30_000);
  if (sent2.status !== 0) onLog('接棒首句发送失败', String(sent2.err || sent2.out).slice(0, 120));

  // —— 捕获新原生 ID 并原子回写（I-086：跨引擎时排除既有旧 ID，只接受全新诞生的 ID）——
  const captured = captureNewNativeId(deps, term, launchEngine, oldNativeId, g0.cwd || root, onLog, preExistingIds);
  if (!captured.ok) {
    onLog('新原生 ID 捕获失败', captured.reason);
    return { ok: false, exitCode: 7, reason: captured.reason };
  }
  const newId = captured.id;
  if (crossEngine) {
    updateRosterEngineAndNativeId(root, role, launchEngine, newId, onLog);
  } else {
    updateRosterNativeId(root, role, newId, onLog);
  }
  if (iso1) {
    const rw2 = rewriteRunSessionScript(engine, iso1.scriptPath, newId, extraArgs);
    if (!rw2.ok) onLog('隔离脚本回写失败', rw2.reason);
  }
  if (crossEngine) {
    // 换指定 Agent：先清旧 4 个隔离标签（置空）再设新 agent/session_id
    deps.hc(['label', term,
      'agent_panel.managed=',
      'agent_panel.profile_id=',
      'agent_panel.profile_name=',
      'agent_panel.instance_dir=',
      `agent_panel.agent=${launchEngine}`,
      `agent_panel.session_id=${newId}`], 15_000);
  } else {
    deps.hc(['label', term, `agent_panel.session_id=${newId}`], 15_000);
  }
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
/** agent-panel 删除 API 支持的引擎白名单（agy 对外一律映射为 antigravity；zcode 等不在内则跳过删除）。 */
const PANEL_DELETE_AGENTS = Object.freeze(new Set(['claude', 'codex', 'antigravity', 'pi', 'kimi']));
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
  if (!PANEL_DELETE_AGENTS.has(agent)) return { ok: false, reason: `引擎 ${agent || '(空)'} 不在 agent-panel 删除白名单（claude/codex/antigravity/pi/kimi）` };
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
    return existsSync(join(convDir, `${newId}.db`)) || existsSync(join(convDir, 'brain', String(newId)));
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
  if (nativeProcessAliveFn(oldEngine, oldId)) return { ok: false, reason: `老原生进程仍存活（${oldEngine} ${String(oldId).slice(0, 12)}…），严禁删除` };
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
 * 还回暂存的 PTY 未发草稿（阶段 059）：读 work/handoffs/<role>/.stashed-draft.txt，经 herdr-core
 * framed bracketed-paste（deps.pasteNoEnter 注入 / deps.herdrSocketPath 显式 socket）无回车原样还回
 * 目标终端输入框，成功后删除暂存；失败/跳过则保留暂存不丢数据并记 onLog 原因。日志仅记字符数
 * （严禁打印草稿原文）；任何异常吞掉绝不阻塞主流程退出码。返回 { restored }。
 */
async function restoreStashedDraftIfAny(root, role, term, deps, onLog) {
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
    console.log(`✓ 已无回车还回 PTY 草稿（${stashed.length} 字符，暂存已清理）`);
    return { restored: true };
  }
  const why = res?.skipped ? `跳过（${String(res?.reason ?? 'unknown').slice(0, 80)}）` : `失败（${String(res?.error ?? 'unknown').slice(0, 120)}）`;
  onLog('PTY 草稿还回未完成', `${why}；暂存保留（${stashed.length} 字符）不丢数据`);
  return { restored: false };
}

/** CLI 入口 resolveContext 成功后置位 { root, role }：failCli 同步把错误行落盘 rotate.log（I-090）。 */
let cliLogCtx = null;

function resolveContext(opts) {
  const root = opts.projectRoot || findProjectRoot(dirname(fileURLToPath(import.meta.url)));
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    failCli(3, '未找到项目根（ledger/roster.md）——请用 --project-root 指定或在 CodingHub 项目内运行');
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
    ?? (member.nativeId && member.nativeId !== '—' ? member.nativeId : null);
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

async function cmdExec({ root, roster, member, caller, opts, deps, onLog }) {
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
    const res = execSurgery({ root, member, lock, hardFallback, fullAccess: roster.fullAccess ?? true, deps, onLog, target: cliTarget });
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

async function cmdComplete({ root, roster: _roster, member, caller, deps, onLog }) {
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
  const flush = flushInboxQueue(root, role, member.hcTerm, { deliver: deps.deliverInbox ?? undefined, onLog });
  console.log(`✓ ${role} 新生解标完成（.inbox 冲刷 ${flush.flushed} 封${flush.failed ? `，失败停冲 ${flush.failed}（遗留 ${flush.remaining} 交 watchdog 补发）` : ''}）`);
  // I-088：五门禁全过 ⇒ 解标冲刷完毕后经 agent-panel POST /api/v1/sessions/delete 彻底删除老原生会话
  // （agy→antigravity）；任一门禁不过或删除失败 ⇒ 打印跳过原因并落盘 rotate.log，零删除调用，
  // 绝不阻塞 --complete 正常退出 0。
  if (!gates.ok) {
    onLog('老原生会话删除跳过', gates.reason);
  } else {
    const del = await deleteOldNativeSessionViaPanel(oldEngine, oldId, { deps });
    if (del.ok) {
      onLog('老原生会话已彻底删除', `${oldEngine} ${String(oldId).slice(0, 12)}…（五门禁全过）`);
      console.log(`✓ 老原生会话已彻底删除（${oldEngine} ${String(oldId).slice(0, 8)}…）`);
    } else {
      onLog('老原生会话删除跳过', del.reason);
    }
  }
  // 阶段 059：解标冲刷与老会话清理完毕 ⇒ 无回车还回暂存的 PTY 未发草稿（失败保留暂存，绝不阻塞退出码 0）
  await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
  return 0;
}

async function cmdForce({ root, roster, member, caller, opts, deps, onLog }) {
  const role = member.role;
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, state, 'force')) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --force（lifecycle=${state ?? 'null'}；D-014 分级介入铁律）`);
  }
  const g = deps.hcGet(member.hcTerm);
  const labels1 = g.error ? {} : (g.labels ?? {});
  const oldNativeId = extractIdFromArgv(member.engine, g.fgArgv)
    ?? (labels1['agent_panel.session_id'] || null)
    ?? (member.nativeId && member.nativeId !== '—' ? member.nativeId : null);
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

  // 强停当前任务 + 仅 1 次写作指令（限时，无第二次重启机会）；I-090：活 CLI 发指令前先单发
  // ctrl+u 清残留输入行（tui 模式严禁 ctrl+c 防误退出），并用 75s > draft_wait 60s 的高可靠超时发送。
  deps.hc(['interrupt', member.hcTerm], 15_000);
  // 阶段 059：ctrl+u 清残留输入行之前先抓屏暂存真实未发草稿（0o600 .stashed-draft.txt，解锁后自动无回车还回）；
  // 仅记字符数，严禁日志泄露草稿原文。
  const cap = captureAndClearTerminalDraft(member.hcTerm, { mode: 'tui', deps, engine: member.engine || '', stashPath: join(handoffDirF, STASHED_DRAFT_FILENAME) });
  if (cap.stashed) onLog('暂存 PTY 未发草稿', `${cap.draft.length} 字符（解锁后自动无回车还回）`);
  const instruct = [
    '# 🔄 正在进行会话新生，请稍候约 1 分钟',
    '',
    `[强制重生] 你已被强制进入会话新生流程（限时 ${Math.round(deps.forceWaitMs() / 60000)} 分钟，仅此一次写作机会）。请立即把交接写进 work/handoffs/${role}/${PENDING_HANDOFF_FILENAME}，核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏。写完即止，脚本会自动接手。`,
  ].join('\n');
  deps.hc(['send', member.hcTerm, instruct], PTY_SEND_TIMEOUT_MS);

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
  const res = execSurgery({ root, member, lock, hardFallback: !produced, fullAccess: roster.fullAccess ?? true, deps, onLog, target: cliTarget });
  if (res.rolledBack === true) await restoreStashedDraftIfAny(root, role, member.hcTerm, deps, onLog);
  if (!res.ok) failCli(res.exitCode, `✗ 强制重生手术失败：${res.reason}（锁留 switching 交 watchdog 死锁检测）`);
  console.log(`✓ 强制重生完成：新原生 ID ${res.newNativeId}${produced ? '（主观交接已吸收）' : '（硬兜底，新会话补写 LATEST.md 后 --complete）'}`);
  return 0;
}

async function cmdCancel({ root, roster, member, caller, deps, onLog }) {
  const role = member.role;
  const { labels } = await readTermLabels(deps, member.hcTerm);
  const state = isRoleRotating(root, role, labels, { now: deps.now });
  if (!canIntervene(caller.role, caller.inHc, role, roster.mode, state, 'cancel')) {
    failCli(4, `✗ 权限拒绝：${caller.role}（inHc=${caller.inHc}）无权对 ${role} 执行 --cancel（lifecycle=${state ?? 'null'}；D-014 分级介入铁律）`);
  }
  if (!state) failCli(5, `✗ ${role} 当前无进行中的新生（无标签亦无锁）`);
  setHcLifecycle(member.hcTerm, '');
  deleteRotateLock(root, role);
  try { unlinkSync(pendingHandoffPath(root, role)); } catch { /* 无草稿 */ }
  const flush = flushInboxQueue(root, role, member.hcTerm, { deliver: deps.deliverInbox ?? undefined, onLog });
  console.log(`✓ ${role} 新生已取消（标签清除、锁与草稿删除、.inbox 回投原会话 ${flush.flushed} 封${flush.failed ? `，失败停冲 ${flush.failed}` : ''}）`);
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

if (process.argv[1] && process.argv[1].endsWith('rotate.mjs')) {
  const args = process.argv.slice(2);
  const opts = { inline: false, hardFallback: false, detachedWorker: false, json: false };
  const pos = [];
  let projectRoot = null;
  let actionFlag = null;
  let searchKeyword = null;
  let searchLimit = SEARCH_DEFAULT_LIMIT;
  const CLI_VALUE_RE = /^[A-Za-z0-9._:/@-]{1,128}$/; // --engine/--model/--effort 值严格校验（防命令注入）
  const CLI_ENGINE_CHOICES = ['claude', 'codex', 'agy', 'pi', 'kimi'];
  const ACTIONS = { '--prepare': 'prepare', '--exec': 'exec', '--complete': 'complete', '--force': 'force', '--cancel': 'cancel' };
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '--help' || a === '-h') {
      console.log('用法：node scripts/rotate.mjs <职位> [--prepare|--exec|--complete|--force|--cancel] [--engine <claude|codex|agy|pi|kimi>] [--model <id>] [--effort <level>] [--project-root <目录>] [--inline] [--hard-fallback]');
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
    const sroot = projectRoot || findProjectRoot(dirname(fileURLToPath(import.meta.url)));
    if (!sroot || !existsSync(join(sroot, 'ledger', 'roster.md'))) {
      failCli(3, '未找到项目根（ledger/roster.md）——请用 --project-root 指定或在 CodingHub 项目内运行');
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
  else if (opts.action === 'force') rc = await cmdForce({ root, roster, member, caller, opts, deps, onLog });
  else rc = await cmdCancel({ root, roster, member, caller, deps, onLog });
  process.exit(rc);
}
