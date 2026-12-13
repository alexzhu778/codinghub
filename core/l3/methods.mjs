// L3 声明式核心 RPC 方法表。
//
// 每个方法只声明「权限 + 参数校验 + 处理器」三件事；传输、错误映射与生命周期
// 全部由 rpc-server.mjs 统一收口。本模块只依赖 Node 内建模块与 L1/L2/scripts
// 的只读辅助，不创建子进程、不写 stdout、不终止宿主进程。

import { computeEffectiveState, normalizeTerminal, probeProjectWatchAndSubcli } from '../l1/herdr-client.mjs';
import {
  CORE_CAPABILITIES,
  CORE_PROTOCOL_VERSION,
  buildEngineCapabilitiesSummary,
  engineUsesWatchIdleCorrection,
} from '../l2/capabilities.mjs';
import { detectSubcliContextAsync, resolveProjectAndCaller } from '../l2/resolver.mjs';
import { LEDGER_CATEGORIES, readLedgerDocument } from '../l2/ledger-read.mjs';
import { ALLOWED_OPS, GLOBAL_SCRIPTS_DIR, runGlobalScriptOp } from '../l2/ops-runner.mjs';
import { allocateCoordIdCore, sendMailCore } from '../l2/send.mjs';
import {
  deleteSchedule,
  listSchedules,
  runScheduleNow,
  toggleSchedule,
  upsertSchedule,
} from '../l2/schedules.mjs';
import {
  enqueueMail,
  kickMail,
  normalizeNativeId,
  readMail,
  readOwnMailbox,
} from '../../scripts/mail.mjs';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

/** 统一 RPC 错误：code 进入响应体，exitCode 供 CLI 直接映射退出码。 */
export class CoreRpcError extends Error {
  constructor(code, message, exitCode = 1) {
    super(String(message ?? code ?? '核心 RPC 错误'));
    this.name = 'CoreRpcError';
    this.code = String(code ?? 'INTERNAL_ERROR');
    this.exitCode = Number.isInteger(Number(exitCode)) ? Number(exitCode) : 1;
  }
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function toText(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' || typeof value === 'bigint') return String(value);
  return '';
}

function toPid(value) {
  const number = Number(value);
  return Number.isInteger(number) && number > 0 ? number : null;
}

function toCount(value) {
  const number = Number(value);
  return Number.isFinite(number) && number >= 0 ? number : 0;
}

function invalidParams(message) {
  return new CoreRpcError('INVALID_PARAMS', message, 2);
}

function ensureParamsObject(params) {
  if (params === undefined || params === null) return {};
  if (!isPlainObject(params)) throw invalidParams('params 必须是 JSON 对象');
  return params;
}

function optionalString(value, field) {
  if (value === undefined || value === null) return null;
  if (typeof value !== 'string') throw invalidParams(`${field} 必须是字符串`);
  const text = value.trim();
  return text === '' ? null : text;
}

function optionalBoolean(value, field) {
  if (value === undefined || value === null) return false;
  if (typeof value !== 'boolean') throw invalidParams(`${field} 必须是布尔值`);
  return value;
}

/** 字符串/数字标量：保留协议字段原值，空字符串归一为 null。 */
function optionalScalar(value, field) {
  if (value === undefined || value === null) return null;
  if (typeof value === 'string') {
    const text = value.trim();
    return text === '' ? null : text;
  }
  if (typeof value === 'number' || typeof value === 'bigint') return value;
  throw invalidParams(`${field} 必须是字符串或数字`);
}

function optionalNonNegativeNumber(value, field) {
  if (value === undefined || value === null) return null;
  const number = Number(value);
  if (!Number.isFinite(number) || number < 0) throw invalidParams(`${field} 必须是非负数`);
  return number;
}

function optionalPositiveNumber(value, field) {
  if (value === undefined || value === null) return null;
  const number = Number(value);
  if (!Number.isFinite(number) || number <= 0) throw invalidParams(`${field} 必须为正数`);
  return number;
}

function optionalPositiveInteger(value, field) {
  if (value === undefined || value === null) return null;
  if (typeof value !== 'number' || !Number.isInteger(value) || value <= 0) {
    throw invalidParams(`${field} 必须为正整数`);
  }
  return value;
}

function optionalStringArray(value, field) {
  if (value === undefined || value === null) return [];
  if (!Array.isArray(value)) throw invalidParams(`${field} 必须是字符串数组`);
  return value.map((item) => {
    if (typeof item !== 'string') throw invalidParams(`${field} 必须是字符串数组`);
    return item;
  });
}

/**
 * 传给 L2 的环境变量白名单：只透传注册表与 tmux / proc 解析所需的键。
 * 严禁透传服务端进程自身的 HC_TERMINAL_ID，否则远程请求会被误认成服务端所在席位。
 */
const RESOLVER_ENV_KEYS = Object.freeze([
  'CODINGHUB_PROJECTS_FILE',
  'MULTI_CLI_PROJECTS_FILE',
  'CODINGHUB_SUBCLI_TMUX_SOCKET',
  'CODINGHUB_TMUX_SOCKET',
  'CODINGHUB_SUBCLI_PROC_ROOT',
]);

function resolverEnv(env) {
  const source = isPlainObject(env) ? env : {};
  const out = {};
  for (const key of RESOLVER_ENV_KEYS) {
    const text = toText(source[key]);
    if (text) out[key] = text;
  }
  return out;
}

/** subcli 探测环境：额外允许显式注入作业标记（协议 caller.subcliJob 同样生效）。 */
function subcliDetectionEnv(env) {
  const out = resolverEnv(env);
  const job = toText(env?.CODINGHUB_SUBCLI_JOB);
  if (job) out.CODINGHUB_SUBCLI_JOB = job;
  return out;
}

function resolverCaller(caller) {
  const source = isPlainObject(caller) ? caller : {};
  return {
    pid: toPid(source.pid),
    cwd: toText(source.cwd) || null,
    hcTermId: toText(source.hcTermId) || null,
    subcliJob: toText(source.subcliJob) || null,
  };
}

function registryProjectsFromContext(ctx) {
  const reader = ctx?.registryReader;
  try {
    const value = typeof reader === 'function'
      ? reader()
      : (reader && typeof reader.read === 'function' ? reader.read() : reader);
    if (Array.isArray(value)) return value;
    if (Array.isArray(value?.projects)) return value.projects;
  } catch { /* 注册表读取失败交由 L2 走默认路径 */ }
  return null;
}

function resolveForCaller(ctx, { explicitProjectRoot = null, terminals = [], terminalsUnavailable = false } = {}) {
  return resolveProjectAndCaller({
    caller: resolverCaller(ctx?.caller),
    explicitProjectRoot: explicitProjectRoot || null,
    terminals: Array.isArray(terminals) ? terminals : [],
    terminalsUnavailable: Boolean(terminalsUnavailable),
    registryProjects: registryProjectsFromContext(ctx),
    procRoot: ctx?.procRoot ?? null,
    env: resolverEnv(ctx?.env),
  });
}

function coreUnavailable(message) {
  return new CoreRpcError('CORE_UNAVAILABLE', message, 3);
}

function terminalListOf(result) {
  if (Array.isArray(result?.terminals)) return result.terminals;
  return null;
}

function clientIsConnected(client) {
  try {
    return typeof client?.isConnected === 'function' ? Boolean(client.isConnected()) : true;
  } catch {
    return false;
  }
}

/** 严格拉取终端列表：未连接时直接尝试实时 RPC；缓存路径失败时再补一次实时 RPC。 */
async function fetchTerminalList(ctx, { all = false } = {}) {
  const client = ctx?.herdrClient;
  if (!client || typeof client.listTerminals !== 'function') {
    throw coreUnavailable('herdr-core 客户端不可用，无法获取终端列表');
  }
  const options = { all: Boolean(all) };
  const attempts = clientIsConnected(client)
    ? [options, { ...options, fresh: true }]
    : [{ ...options, fresh: true }];
  let lastError = null;
  for (const attempt of attempts) {
    try {
      const result = await client.listTerminals(attempt);
      const terminals = terminalListOf(result);
      if (terminals !== null) {
        return {
          terminals,
          fromCache: Boolean(result?.fromCache),
          seq: toCount(result?.seq),
        };
      }
    } catch (error) {
      lastError = error;
    }
  }
  throw coreUnavailable(`无法从 herdr-core 获取终端列表：${lastError?.message ?? '未连接'}`);
}

/** 拉取终端列表并显式区分「未配置 herdrClient」与「已配置但拉取失败（unavailable: true）」。 */
async function safeTerminalListStatus(ctx, { all = true } = {}) {
  const client = ctx?.herdrClient;
  if (!client || typeof client.listTerminals !== 'function') {
    return { terminals: [], unavailable: false };
  }
  try {
    const result = await fetchTerminalList(ctx, { all });
    return { terminals: result.terminals, unavailable: false };
  } catch {
    return { terminals: [], unavailable: true };
  }
}

/** 严格获取单个终端：未连接时直接尝试实时 RPC；缓存路径失败时再补一次实时 RPC。 */
async function fetchTerminal(ctx, terminal) {
  const client = ctx?.herdrClient;
  if (!client || typeof client.getTerminal !== 'function') {
    throw coreUnavailable('herdr-core 客户端不可用，无法获取终端');
  }
  const attempts = clientIsConnected(client) ? [undefined, { fresh: true }] : [{ fresh: true }];
  let lastError = null;
  for (const options of attempts) {
    try {
      const result = options === undefined
        ? await client.getTerminal(terminal)
        : await client.getTerminal(terminal, options);
      if (isPlainObject(result) && isPlainObject(result.terminal)) {
        return { terminal: result.terminal, fromCache: Boolean(result.fromCache) };
      }
      if (isPlainObject(result) && result.terminal === null) {
        return { terminal: null, fromCache: Boolean(result.fromCache) };
      }
    } catch (error) {
      if (error?.code === 'NOT_FOUND') return { terminal: null, fromCache: false };
      lastError = error;
    }
  }
  throw coreUnavailable(`无法从 herdr-core 获取终端 ${terminal}：${lastError?.message ?? '未连接'}`);
}

function herdrStats(ctx) {
  const client = ctx?.herdrClient;
  let stats = {};
  try {
    if (typeof client?.getStats === 'function') stats = client.getStats() ?? {};
  } catch {
    stats = {};
  }
  let connected = stats?.connected;
  if (connected === undefined) {
    try {
      connected = typeof client?.isConnected === 'function' ? client.isConnected() : false;
    } catch {
      connected = false;
    }
  }
  return {
    connected: Boolean(connected),
    seq: toCount(stats?.seq),
    terminalCount: toCount(stats?.terminalCount),
    lastEventMs: toCount(stats?.lastEventMs),
    reconnects: toCount(stats?.reconnects),
  };
}

function memberForTerminal(members, terminal) {
  const wanted = new Set();
  for (const value of [terminal?.address, terminal?.name]) {
    const text = toText(value);
    if (text && text !== '—') wanted.add(text);
  }
  if (wanted.size === 0) return null;
  const list = Array.isArray(members) ? members : [];
  return list.find((member) => {
    if (!member || member.role === 'human') return false;
    const term = toText(member.hcTerm);
    return Boolean(term) && term !== '—' && wanted.has(term);
  }) ?? null;
}

function degradedProbe() {
  return { watchArmed: false, watchIdle: false, runningSubclis: 0 };
}

/** 将终端规整为合同约定的 EnrichedTerminal 形状，并合成 effectiveState。 */
function enrichTerminal(raw, project, members) {
  const terminal = normalizeTerminal(raw);
  const member = memberForTerminal(members, terminal);
  const projectRoot = project?.projectRoot ?? null;
  const probe = projectRoot && member
    ? probeProjectWatchAndSubcli(projectRoot, toText(member.name) || toText(member.role))
    : degradedProbe();
  const statusApp = isPlainObject(terminal.status) ? toText(terminal.status.app) : '';
  const memberEngine = toText(member?.engine);
  const watchIdleCorrection = Boolean(
    (statusApp && engineUsesWatchIdleCorrection(statusApp))
    || (memberEngine && engineUsesWatchIdleCorrection(memberEngine)),
  );
  return {
    address: terminal.address,
    name: terminal.name,
    state: terminal.state,
    pid: terminal.pid,
    fgPid: terminal.fgPid,
    cwd: terminal.cwd,
    status: terminal.status,
    statusMs: terminal.statusMs,
    turn: terminal.turn,
    labels: terminal.labels,
    effectiveState: computeEffectiveState(terminal, { ...probe, watchIdleCorrection }),
  };
}

function optionalProjectContext(ctx, explicitProjectRoot, terminals) {
  try {
    const resolved = resolveForCaller(ctx, { explicitProjectRoot, terminals });
    if (!resolved || resolved.error) return null;
    return resolved;
  } catch {
    return null;
  }
}

/** 新 1B 声明式方法的统一 subcli 护栏：命中即 SUBCLI_FORBIDDEN（exit 2）。 */
async function assertNotInSubcliRpc(ctx, methodName) {
  const env = isPlainObject(ctx?.env) ? ctx.env : {};
  const caller = resolverCaller(ctx?.caller);
  const subcli = await detectSubcliContextAsync({
    env: subcliDetectionEnv(env),
    caller,
    callerPid: caller.pid ?? null,
    procRoot: ctx?.procRoot ?? null,
    execFileImpl: ctx?.execFileImpl ?? null,
  });
  if (subcli?.inSubcli) {
    throw new CoreRpcError(
      'SUBCLI_FORBIDDEN',
      `subcli 任务内禁止调用 ${methodName}（${subcli.job ?? 'unknown'}）`,
      2,
    );
  }
}

/** 解析目标项目；失败统一映射为 PROJECT_NOT_FOUND / CORE_UNAVAILABLE（exit 3）。 */
async function resolveProjectOrThrow(ctx, explicitProjectRoot = null) {
  const { terminals, unavailable } = await safeTerminalListStatus(ctx, { all: true });
  const resolved = resolveForCaller(ctx, { explicitProjectRoot, terminals, terminalsUnavailable: unavailable });
  if (!resolved || resolved.error) {
    throw new CoreRpcError(
      resolved?.error ?? 'PROJECT_NOT_FOUND',
      resolved?.message ?? '未能解析项目根',
      3,
    );
  }
  return resolved;
}

function buildLiveByTerm(terminals, project, members) {
  const out = {};
  const list = Array.isArray(terminals) ? terminals : [];
  for (const member of Array.isArray(members) ? members : []) {
    if (!member || member.role === 'human') continue;
    const term = toText(member.hcTerm);
    if (!term || term === '—') continue;
    const raw = list.find((terminal) => {
      const normalized = normalizeTerminal(terminal);
      return normalized.address === term || normalized.name === term;
    });
    if (!raw) continue;
    const enriched = enrichTerminal(raw, project, members);
    out[term] = {
      state: enriched.state,
      status: enriched.status,
      effectiveState: enriched.effectiveState,
    };
  }
  return out;
}

// ---------- 参数校验器 ----------

function validateNoParams(params) {
  ensureParamsObject(params);
  return {};
}

function validateHcList(params) {
  const source = ensureParamsObject(params);
  const out = {};
  if (source.all !== undefined && source.all !== null) {
    if (typeof source.all !== 'boolean') throw invalidParams('all 必须是布尔值');
    out.all = source.all;
  }
  const projectRoot = optionalString(source.projectRoot, 'projectRoot');
  if (projectRoot) out.projectRoot = projectRoot;
  return out;
}

function validateHcGet(params) {
  const source = ensureParamsObject(params);
  const terminal = toText(source.terminal);
  if (!terminal) throw invalidParams('hc.get 需要非空 terminal');
  const out = { terminal };
  const projectRoot = optionalString(source.projectRoot, 'projectRoot');
  if (projectRoot) out.projectRoot = projectRoot;
  return out;
}

function validateProjectResolve(params) {
  const source = ensureParamsObject(params);
  const out = {};
  const projectRoot = optionalString(source.projectRoot, 'projectRoot');
  if (projectRoot) out.projectRoot = projectRoot;
  return out;
}

function validateWhoList(params) {
  const source = ensureParamsObject(params);
  const out = {};
  const projectRoot = optionalString(source.projectRoot, 'projectRoot');
  if (projectRoot) out.projectRoot = projectRoot;
  return out;
}

function validateMailRead(params) {
  const source = ensureParamsObject(params);
  const out = {};
  const projectRoot = optionalString(source.projectRoot, 'projectRoot');
  if (projectRoot) out.projectRoot = projectRoot;
  const role = optionalString(source.role, 'role');
  if (role) out.role = role;
  return out;
}

function validateCoordNextId(params) {
  const source = ensureParamsObject(params);
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    idempotencyKey: optionalString(source.idempotencyKey, 'idempotencyKey'),
  };
}

function validateMailSend(params) {
  const source = ensureParamsObject(params);
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    to: optionalString(source.to, 'to'),
    type: optionalString(source.type, 'type'),
    stage: optionalScalar(source.stage, 'stage'),
    id: optionalScalar(source.id, 'id'),
    round: optionalScalar(source.round, 'round'),
    verdict: optionalScalar(source.verdict, 'verdict'),
    pass: optionalScalar(source.pass, 'pass'),
    fail: optionalScalar(source.fail, 'fail'),
    block: optionalScalar(source.block, 'block'),
    code: optionalScalar(source.code, 'code'),
    metric: optionalScalar(source.metric, 'metric'),
    role: optionalScalar(source.role, 'role'),
    from: optionalString(source.from, 'from'),
    freeText: optionalStringArray(source.freeText, 'freeText'),
    wait: optionalBoolean(source.wait, 'wait'),
    waitTimeoutMs: optionalNonNegativeNumber(source.waitTimeoutMs, 'waitTimeoutMs'),
    bypassRotateQueue: optionalBoolean(source.bypassRotateQueue, 'bypassRotateQueue'),
    sessionScoped: optionalBoolean(source.sessionScoped, 'sessionScoped'),
    boundNativeId: optionalString(source.boundNativeId, 'boundNativeId'),
    urgent: optionalBoolean(source.urgent, 'urgent'),
    clearDraft: optionalBoolean(source.clearDraft, 'clearDraft'),
    force: optionalBoolean(source.force, 'force'),
    idempotencyKey: optionalString(source.idempotencyKey, 'idempotencyKey'),
  };
}

function validateLedgerRead(params) {
  const source = ensureParamsObject(params);
  const category = optionalString(source.category, 'category');
  if (!category || !LEDGER_CATEGORIES.includes(category)) {
    throw invalidParams(`category 必须是以下之一：${LEDGER_CATEGORIES.join('|')}`);
  }
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    category,
    selector: optionalScalar(source.selector, 'selector'),
    latest: optionalPositiveInteger(source.latest, 'latest'),
  };
}

function validateOpsExec(params) {
  const source = ensureParamsObject(params);
  const op = optionalString(source.op, 'op');
  if (!op || !ALLOWED_OPS.includes(op)) {
    throw invalidParams(`不支持的运维 op：${op || '(空)'}（允许：${ALLOWED_OPS.join(', ')}）`);
  }
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    op,
    args: optionalStringArray(source.args, 'args'),
    timeoutMs: optionalPositiveNumber(source.timeoutMs, 'timeoutMs'),
    idempotencyKey: optionalString(source.idempotencyKey, 'idempotencyKey'),
  };
}

function validateScheduleList(params) {
  const source = ensureParamsObject(params);
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
  };
}

function validateScheduleUpsert(params) {
  const source = ensureParamsObject(params);
  if (!isPlainObject(source.task)) throw invalidParams('task 必须是对象');
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    task: source.task,
  };
}

function validateScheduleDelete(params) {
  const source = ensureParamsObject(params);
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    id: optionalString(source.id, 'id'),
  };
}

function validateScheduleToggle(params) {
  const source = ensureParamsObject(params);
  if (typeof source.enabled !== 'boolean') throw invalidParams('enabled 必须是布尔值');
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    id: optionalString(source.id, 'id'),
    enabled: source.enabled,
  };
}

function validateScheduleRunNow(params) {
  const source = ensureParamsObject(params);
  return {
    projectRoot: optionalString(source.projectRoot, 'projectRoot'),
    id: optionalString(source.id, 'id'),
  };
}

// ---------- 处理器 ----------

function handleCoreHealth(ctx) {
  const result = {
    ok: true,
    pid: process.pid,
    socketPath: toText(ctx?.socketPath) || null,
    herdr: herdrStats(ctx),
    methods: Object.keys(CORE_METHODS),
    scriptsDir: GLOBAL_SCRIPTS_DIR,
    version: '1B',
    protocolVersion: CORE_PROTOCOL_VERSION,
    capabilities: [...CORE_CAPABILITIES],
    engines: buildEngineCapabilitiesSummary(),
  };
  // 阶段 108 S3（T482）：可选桥指标；未注入时省略字段，既有调用方 100% 兼容。
  if (typeof ctx?.getBridgeMetrics === 'function') {
    try {
      result.bridgeMetrics = ctx.getBridgeMetrics();
    } catch { /* 指标读取失败绝不影响 health */ }
  }
  return result;
}

async function handleHcList(ctx, params) {
  const list = await fetchTerminalList(ctx, { all: params.all === true });
  const project = optionalProjectContext(ctx, params.projectRoot ?? null, list.terminals);
  const members = Array.isArray(project?.roster?.members) ? project.roster.members : [];
  return {
    terminals: list.terminals.map((terminal) => enrichTerminal(terminal, project, members)),
    fromCache: list.fromCache,
    seq: list.seq,
  };
}

async function handleHcGet(ctx, params) {
  const result = await fetchTerminal(ctx, params.terminal);
  if (!result.terminal) {
    throw new CoreRpcError('NOT_FOUND', `未找到终端：${params.terminal}`, 1);
  }
  const project = optionalProjectContext(ctx, params.projectRoot ?? null, [result.terminal]);
  const members = Array.isArray(project?.roster?.members) ? project.roster.members : [];
  return {
    terminal: enrichTerminal(result.terminal, project, members),
    fromCache: result.fromCache,
  };
}

async function handleProjectResolve(ctx, params) {
  const { terminals, unavailable } = await safeTerminalListStatus(ctx, { all: true });
  const resolved = resolveForCaller(ctx, {
    explicitProjectRoot: params.projectRoot ?? null,
    terminals,
    terminalsUnavailable: unavailable,
  });
  if (!resolved || resolved.error) {
    throw new CoreRpcError(
      resolved?.error ?? 'PROJECT_NOT_FOUND',
      resolved?.message ?? '未能在注册表项目中定位调用方归属',
      3,
    );
  }
  const caller = isPlainObject(resolved.caller) ? resolved.caller : {};
  return {
    projectRoot: resolved.projectRoot,
    via: resolved.via,
    caller: {
      role: caller.role ?? null,
      name: caller.name ?? null,
      position: caller.position ?? null,
      hcTerm: caller.hcTerm ?? null,
      inHc: Boolean(caller.inHc),
      unmapped: Boolean(caller.unmapped),
    },
  };
}

/** seat-runtime.json 条目/成员 nativeId 归一：空串与占位符（—/-/–）一律归一为 null。 */
function seatRuntimeNativeId(raw) {
  if (typeof raw === 'number' && Number.isFinite(raw)) return String(raw);
  if (typeof raw !== 'string') return null;
  const text = raw.trim();
  if (!text || text === '—' || text === '-' || text === '–') return null;
  return text;
}

function seatRuntimeScalar(raw) {
  if (typeof raw === 'string') {
    const text = raw.trim();
    return text === '' ? null : text;
  }
  if (typeof raw === 'number' && Number.isFinite(raw)) return String(raw);
  return null;
}

/**
 * 读取 `<项目>/work/runtime/seat-runtime.json` 的 members 映射（阶段 138 · T585 / I-297）。
 * 文件缺失/损坏一律回落空映射（永不抛错，不影响 who 主流程）。
 */
export function readSeatRuntimeMembers(projectRoot) {
  const out = {};
  if (!projectRoot) return out;
  try {
    const parsed = JSON.parse(readFileSync(join(String(projectRoot), 'work', 'runtime', 'seat-runtime.json'), 'utf8'));
    const members = isPlainObject(parsed?.members) ? parsed.members : {};
    for (const [name, raw] of Object.entries(members)) {
      if (!isPlainObject(raw)) continue;
      out[name] = {
        model: seatRuntimeScalar(raw.model),
        effort: seatRuntimeScalar(raw.effort),
        readAt: seatRuntimeScalar(raw.readAt),
        nativeId: seatRuntimeNativeId(raw.nativeId),
      };
    }
  } catch { /* 无落盘数据 ⇒ 全部 runtime 为 null */ }
  return out;
}

/**
 * 为 who 成员列表逐个附 `runtime` 字段：按名字取 seat-runtime 条目，
 * 且条目 nativeId 必须与成员当前 nativeId 一致（不匹配/无数据 ⇒ null，防旧会话数据串号）。
 */
export function attachSeatRuntimeToMembers(members, runtimeMembers) {
  const list = Array.isArray(members) ? members : [];
  const byName = isPlainObject(runtimeMembers) ? runtimeMembers : {};
  return list.map((member) => {
    if (!isPlainObject(member)) return { ...member, runtime: null };
    const name = toText(member.name) || toText(member.role);
    const entry = name ? byName[name] : null;
    if (!entry) return { ...member, runtime: null };
    const entryNativeId = seatRuntimeNativeId(entry.nativeId);
    if (entryNativeId !== seatRuntimeNativeId(member.nativeId)) {
      return { ...member, runtime: null };
    }
    return {
      ...member,
      runtime: {
        model: seatRuntimeScalar(entry.model),
        effort: seatRuntimeScalar(entry.effort),
        readAt: seatRuntimeScalar(entry.readAt),
        nativeId: entryNativeId,
      },
    };
  });
}

async function handleWhoList(ctx, params) {
  const { terminals, unavailable } = await safeTerminalListStatus(ctx, { all: true });
  const resolved = resolveForCaller(ctx, {
    explicitProjectRoot: params.projectRoot ?? null,
    terminals,
    terminalsUnavailable: unavailable,
  });
  if (!resolved || resolved.error) {
    throw new CoreRpcError(
      resolved?.error ?? 'PROJECT_NOT_FOUND',
      resolved?.message ?? '未能在注册表项目中定位调用方归属',
      3,
    );
  }
  const members = Array.isArray(resolved.roster?.members) ? resolved.roster.members : [];
  // 阶段 138（T585 / I-297）：附带席位运行时只读快照（seat-runtime.json），nativeId 不匹配时为 null。
  const runtimeMembers = readSeatRuntimeMembers(resolved.projectRoot);
  return {
    projectRoot: resolved.projectRoot,
    via: resolved.via,
    mode: toText(resolved.roster?.mode) || 'M',
    members: attachSeatRuntimeToMembers(members, runtimeMembers),
    liveByTerm: buildLiveByTerm(terminals, { projectRoot: resolved.projectRoot }, members),
  };
}

function filterNonHumanMembers(roster) {
  const members = Array.isArray(roster?.members) ? roster.members : [];
  return members.filter((member) => member && member.role !== 'human');
}

function nonHumanRosterRecipients(roster) {
  return filterNonHumanMembers(roster).map((m) => toText(m.name) || toText(m.role)).filter(Boolean);
}

/** 将计划任务引擎的带码错误映射为核心 RPC 错误；其余错误按内部错误收口。 */
function rethrowScheduleError(err) {
  if (err?.code === 'INVALID_PARAMS') {
    throw new CoreRpcError('INVALID_PARAMS', err.message, 2);
  }
  if (err?.code === 'NOT_FOUND') {
    throw new CoreRpcError('NOT_FOUND', err.message, 1);
  }
  throw new CoreRpcError('INTERNAL_ERROR', err?.message ?? String(err ?? '计划任务操作失败'), 1);
}

function resolveCallerLang(ctx) {
  const candidate = typeof ctx?.caller?.lang === 'string' && ctx.caller.lang.trim()
    ? ctx.caller.lang
    : (typeof ctx?.request?.caller?.lang === 'string' ? ctx.request.caller.lang : '');
  const raw = candidate.trim().toLowerCase();
  return raw === 'zh' || raw === 'en' ? raw : null;
}

async function handleMailRead(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'mail.read');
  const lang = resolveCallerLang(ctx);

  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  const resolvedCaller = isPlainObject(resolved.caller) ? resolved.caller : {};
  let targetRole = '';

  if (resolvedCaller.inHc) {
    const ownRole = toText(resolvedCaller.role);
    if (resolvedCaller.unmapped || !ownRole) {
      throw new CoreRpcError(
        'ROLE_UNMAPPED',
        lang === 'en'
          ? 'Unable to map caller herdr terminal to a project roster seat; mailbox read denied'
          : '无法将调用方 herdr 终端映射到项目 roster 席位，禁止读取信箱',
        3,
      );
    }
    const requested = toText(params.role);
    if (requested && requested !== ownRole) {
      throw new CoreRpcError(
        'ROLE_UNMAPPED',
        `越权：只能读取本人席位（${ownRole}）的信箱，拒绝代读 ${requested}`,
        3,
      );
    }
    targetRole = ownRole;
  } else {
    const requested = toText(params.role);
    if (!requested) {
      throw new CoreRpcError(
        'INVALID_PARAMS',
        lang === 'en' ? 'Host call to mail.read requires role' : '宿主机调用 mail.read 必须传入 role',
        2,
      );
    }
    const member = filterNonHumanMembers(resolved.roster)
      .find((item) => toText(item.role) === requested || toText(item.name) === requested) ?? null;
    if (!member) {
      throw new CoreRpcError(
        'ROLE_UNMAPPED',
        lang === 'en'
          ? `Role is not a non-human member in project roster: ${requested}`
          : `role 不在项目 roster 非 human 成员内：${requested}`,
        3,
      );
    }
    targetRole = toText(member.role) || toText(member.name) || requested;
  }

  const lines = [];
  const kick = typeof ctx?.kickMail === 'function' ? ctx.kickMail : kickMail;
  const readResult = readOwnMailbox(resolved.projectRoot, targetRole, {
    out: (line) => lines.push(String(line ?? '')),
    kick,
  });
  const count = toCount(readResult?.count);
  let output = lines.join('\n');
  if (lang === 'en' && count === 0 && output.includes('没有未读信')) {
    output = `(Post office: ${targetRole} has no unread mail)`;
  }
  return {
    ok: Boolean(readResult?.ok),
    projectRoot: resolved.projectRoot,
    role: targetRole,
    count,
    delivered: Array.isArray(readResult?.delivered) ? readResult.delivered.slice() : [],
    remaining: toCount(readResult?.remaining),
    output,
  };
}

/** 1B：coord.nextId —— 自动经 L2 resolver 确定项目与 owner，再原子领取协调编号。 */
async function handleCoordNextId(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'coord.nextId');
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  const resolvedCaller = isPlainObject(resolved.caller) ? resolved.caller : {};
  const owner = toText(resolvedCaller.name) || toText(resolvedCaller.role) || null;
  return allocateCoordIdCore(resolved.projectRoot, {
    owner,
    idempotencyKey: params.idempotencyKey ?? null,
  });
}

/** 1B：mail.send —— 100% 复用 L2 传话内核，邮局存储/在场探测/kick 均由本层注入。 */
async function handleMailSend(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'mail.send');
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  const resolvedCaller = isPlainObject(resolved.caller) ? resolved.caller : {};

  const mailStore = {
    enqueueMail,
    readMail,
    normalizeNativeId,
    kickMail: typeof ctx?.kickMail === 'function' ? ctx.kickMail : kickMail,
  };

  const client = ctx?.herdrClient;
  const getTerminal = client && typeof client.getTerminal === 'function'
    ? async (terminal) => {
        try {
          return await fetchTerminal(ctx, terminal);
        } catch {
          return null;
        }
      }
    : null;

  const env = isPlainObject(ctx?.env) ? ctx.env : {};
  const waitTimeoutMs = params.waitTimeoutMs
    ?? (Number(env.SEND_MAIL_WAIT_MS) || 600_000);
  const waitPollMs = ctx?.waitPollMs
    ?? (Number(env.SEND_MAIL_POLL_MS) || 2000);

  return sendMailCore(resolved.projectRoot, params, {
    caller: resolvedCaller,
    mailStore,
    getTerminal,
    sleepImpl: typeof ctx?.sleepImpl === 'function' ? ctx.sleepImpl : null,
    waitTimeoutMs,
    waitPollMs,
  });
}

/** 1B：ledger.read —— 直接转发 L2 台账只读查询，错误码与 scripts/read.mjs 对齐。 */
async function handleLedgerRead(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'ledger.read');
  const lang = resolveCallerLang(ctx);
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  try {
    return readLedgerDocument(resolved.projectRoot, {
      category: params.category,
      selector: params.selector ?? null,
      latest: params.latest ?? null,
    });
  } catch (err) {
    if (lang === 'en' && err && typeof err === 'object' && err.code) {
      const code = String(err.code);
      const exitCode = Number.isInteger(err.exitCode) ? err.exitCode : (code === 'INVALID_PARAMS' ? 2 : 1);
      if (code === 'NOT_FOUND') {
        const target = [params.category, params.selector].filter(Boolean).join(' ');
        throw new CoreRpcError('NOT_FOUND', `No matching ledger entry found: ${target || '(empty)'}`, exitCode);
      }
      if (code === 'INVALID_PARAMS') {
        throw new CoreRpcError('INVALID_PARAMS', `Invalid ledger.read parameters: ${params.category || '(empty)'}`, exitCode);
      }
    }
    throw err;
  }
}

/** seat-env --all 允许无项目根；其余 op 必须命中项目。 */
async function resolveOpsTarget(ctx, params) {
  const { terminals, unavailable } = await safeTerminalListStatus(ctx, { all: true });
  const resolved = resolveForCaller(ctx, {
    explicitProjectRoot: params.projectRoot ?? null,
    terminals,
    terminalsUnavailable: unavailable,
  });
  if (resolved && !resolved.error) {
    const caller = isPlainObject(resolved.caller) ? resolved.caller : {};
    return {
      projectRoot: resolved.projectRoot,
      caller: {
        inHc: Boolean(caller.inHc),
        hcTerm: toText(caller.hcTerm) || null,
        role: toText(caller.role) || null,
        position: toText(caller.position) || null,
      },
    };
  }

  const isSeatEnvAll = params.op === 'seat-env' && params.args.includes('--all');
  if (isSeatEnvAll) {
    const rawCaller = isPlainObject(ctx?.caller) ? ctx.caller : {};
    const hcTerm = toText(rawCaller.hcTermId) || null;
    return {
      projectRoot: null,
      caller: { inHc: Boolean(hcTerm), hcTerm, role: null, position: null },
    };
  }

  throw new CoreRpcError(
    resolved?.error ?? 'PROJECT_NOT_FOUND',
    resolved?.message ?? '未能解析项目根',
    3,
  );
}

/** 1B：ops.exec —— 异步执行白名单全局脚本，子进程退出码属于正常业务返回。 */
async function handleOpsExec(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'ops.exec');
  const target = await resolveOpsTarget(ctx, params);
  if (
    params.op === 'subcli'
    && (target.caller?.position === 'verifier' || target.caller?.role === 'verifier')
  ) {
    throw new CoreRpcError('FORBIDDEN_VERIFIER_SUBCLI', 'verifier 角色禁止调用 subcli', 4);
  }
  return runGlobalScriptOp({
    op: params.op,
    args: params.args,
    projectRoot: target.projectRoot,
    caller: target.caller,
    env: ctx?.env ?? process.env,
    lang: resolveCallerLang(ctx),
    timeoutMs: params.timeoutMs ?? undefined,
    idempotencyKey: params.idempotencyKey ?? null,
    spawnImpl: typeof ctx?.spawnImpl === 'function' ? ctx.spawnImpl : null,
  });
}

async function handleScheduleList(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'schedule.list');
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  try {
    return listSchedules(resolved.projectRoot);
  } catch (err) {
    rethrowScheduleError(err);
  }
}

async function handleScheduleUpsert(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'schedule.upsert');
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  const allowedRecipients = nonHumanRosterRecipients(resolved.roster);
  try {
    return upsertSchedule(resolved.projectRoot, params.task, { allowedRecipients });
  } catch (err) {
    rethrowScheduleError(err);
  }
}

async function handleScheduleDelete(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'schedule.delete');
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  try {
    return deleteSchedule(resolved.projectRoot, params.id);
  } catch (err) {
    rethrowScheduleError(err);
  }
}

async function handleScheduleToggle(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'schedule.toggle');
  const lang = resolveCallerLang(ctx);
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  try {
    return toggleSchedule(resolved.projectRoot, params.id, params.enabled, { allowedRecipients: nonHumanRosterRecipients(resolved.roster) });
  } catch (err) {
    if (lang === 'en' && err?.code === 'INVALID_PARAMS' && typeof err.message === 'string' && err.message.includes('收件人不在允许列表内')) {
      const idx = err.message.indexOf('：');
      const seat = idx >= 0 ? err.message.slice(idx + 1).trim() : '';
      throw new CoreRpcError('INVALID_PARAMS', `Recipient is not in allowed roster list: ${seat}`, 2);
    }
    rethrowScheduleError(err);
  }
}

async function handleScheduleRunNow(ctx, params) {
  await assertNotInSubcliRpc(ctx, 'schedule.runNow');
  const lang = resolveCallerLang(ctx);
  const resolved = await resolveProjectOrThrow(ctx, params.projectRoot ?? null);
  const allowedRecipients = nonHumanRosterRecipients(resolved.roster);
  const deliverFn = async ({ projectRoot, task, signed }) => {
    if (!allowedRecipients.includes(task.to)) {
      const err = new Error(
        lang === 'en'
          ? `Recipient is no longer in roster.md: ${task.to}`
          : `收件人已不在席位表（roster.md）中：${task.to}`,
      );
      err.code = 'RECIPIENT_NOT_IN_ROSTER';
      err.disableSchedule = true;
      throw err;
    }
    const res = enqueueMail(projectRoot, {
      from: 'scheduler',
      to: task.to,
      type: 'schedule_trigger',
      system: true,
      signed,
    });
    await (ctx?.kickMail ?? kickMail)(projectRoot, task.to);
    return { mailId: res.id };
  };
  try {
    return await runScheduleNow(resolved.projectRoot, params.id, { deliverFn });
  } catch (err) {
    rethrowScheduleError(err);
  }
}

/** 单一声明式方法表（顺序即 core.health.methods 的输出顺序）。 */
export const CORE_METHODS = Object.freeze({
  'core.health': Object.freeze({
    permission: 'public',
    validate: validateNoParams,
    handler: handleCoreHealth,
  }),
  'hc.list': Object.freeze({
    permission: 'read',
    validate: validateHcList,
    handler: handleHcList,
  }),
  'hc.get': Object.freeze({
    permission: 'read',
    validate: validateHcGet,
    handler: handleHcGet,
  }),
  'project.resolve': Object.freeze({
    permission: 'read',
    validate: validateProjectResolve,
    handler: handleProjectResolve,
  }),
  'who.list': Object.freeze({
    permission: 'read',
    validate: validateWhoList,
    handler: handleWhoList,
  }),
  'mail.read': Object.freeze({
    permission: 'seat_or_host',
    validate: validateMailRead,
    handler: handleMailRead,
  }),
  'coord.nextId': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateCoordNextId,
    handler: handleCoordNextId,
  }),
  'mail.send': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateMailSend,
    handler: handleMailSend,
  }),
  'ledger.read': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateLedgerRead,
    handler: handleLedgerRead,
  }),
  'ops.exec': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateOpsExec,
    handler: handleOpsExec,
  }),
  'schedule.list': Object.freeze({
    permission: 'read',
    validate: validateScheduleList,
    handler: handleScheduleList,
  }),
  'schedule.upsert': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateScheduleUpsert,
    handler: handleScheduleUpsert,
  }),
  'schedule.delete': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateScheduleDelete,
    handler: handleScheduleDelete,
  }),
  'schedule.toggle': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateScheduleToggle,
    handler: handleScheduleToggle,
  }),
  'schedule.runNow': Object.freeze({
    permission: 'project_member_or_host',
    validate: validateScheduleRunNow,
    handler: handleScheduleRunNow,
  }),
});
