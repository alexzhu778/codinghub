#!/usr/bin/env node
// CodingHub MCP stdio 服务（阶段 109 S1 / T484）
// 零外部依赖、零业务逻辑复制：仅把 MCP 请求转译成统一内核 codinghub-core.sock 的 UDS RPC。
// stdout 只允许单行 JSON-RPC 2.0 响应帧，任何诊断信息一律走 stderr；纯异步实现，零同步子进程、零同步阻塞。

import { realpathSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS,
  DEFAULT_OPS_TIMEOUT_MS,
  DEFAULT_RPC_TIMEOUT_MS,
  callCoreRpc,
  resolveCoreSocketPath,
} from './chub.mjs';

export const MCP_PROTOCOL_VERSIONS = Object.freeze(['2025-03-26', '2024-11-05']);
export const MCP_SUPPORTED_ENGINES = Object.freeze(['agy', 'claude', 'codex', 'opencode', 'generic']);

const DEFAULT_PROTOCOL_VERSION = MCP_PROTOCOL_VERSIONS[0];
const SERVER_INFO = Object.freeze({ name: 'codinghub', version: '1.0.0' });
const SESSION_ROLES = Object.freeze(['leader', 'supervisor', 'verifier', 'human']);
const SNIPPET_ROLES = Object.freeze(['leader', 'supervisor', 'verifier']);
const TOOL_NAMES = Object.freeze(['codinghub_mail_read', 'codinghub_send', 'codinghub_subcli']);
const SEND_FORBIDDEN_FIELDS = Object.freeze(['freeText', 'from', 'force', 'bypassRotateQueue']);
const SUBCLI_BLOCKED_SUBCOMMANDS = Object.freeze(['attach', '_pane']);
const SUBCLI_SUBCOMMANDS_TEXT = 'spawn / run / resume / status / cancel / merge / rollback / discard / adopt / gc';
const PROJECT_RESOLVE_TIMEOUT_MS = 3000;

const SUBCLI_FORBIDDEN_TEXT = '[SUBCLI_FORBIDDEN] subcli 任务内禁止调用 CodingHub MCP 工具';
const CORE_UNAVAILABLE_TEXT = '[CORE_UNAVAILABLE] 测试隔离态（CODINGHUB_TEST=1）禁止默认连向宿主机 socket；请显式设置 CODINGHUB_CORE_SOCK';
const SEND_FORBIDDEN_TEXT = '[INVALID_PARAMS] codinghub_send 禁止传入 freeText / from / force / bypassRotateQueue';
const SUBCLI_ARGS_TEXT = '[INVALID_PARAMS] codinghub_subcli 需要非空的 args 字符串数组（如 ["status","--json"]）';
const SUBCLI_INTERACTIVE_TEXT = '[INVALID_PARAMS] 交互式或内部子命令不支持经 MCP 调用，请在终端使用 codinghub subcli attach';
const SUBCLI_VERIFIER_TEXT = '[FORBIDDEN] verifier 席位禁止调用 codinghub_subcli';
const PROTOCOL_UNSUPPORTED_FALLBACK = '协议版本不兼容；请重启 codinghub.service 或升级客户端';

function isPlainObject(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function toText(value) {
  return typeof value === 'string' ? value.trim() : '';
}

function optionalText(value) {
  const text = toText(value);
  return text || null;
}

function optionalScalar(value) {
  if (typeof value === 'string') {
    const text = value.trim();
    return text || null;
  }
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  return null;
}

// ---------------------------------------------------------------------------
// 工具目录（顺序固定、描述精简，保证 prompt cache 稳定且序列化长度受控）
// ---------------------------------------------------------------------------

function mailReadTool() {
  return {
    name: 'codinghub_mail_read',
    description: '读取并签收当前席位未读邮局信件，返回正文与续挂提示（空信箱返回提示文本）。',
    inputSchema: {
      type: 'object',
      properties: {
        projectRoot: { type: 'string', description: '项目根目录，缺省按调用方 cwd 经内核解析' },
        role: { type: 'string', description: '宿主机代读席位角色；终端内席位只能读本人信箱' },
      },
      additionalProperties: false,
    },
  };
}

function sendTool() {
  return {
    name: 'codinghub_send',
    description: '向项目邮局投递协议信件，返回内核投递回执；nextId=true 时改为原子领取协调编号（C###）。字段语义同 codinghub send，不接受自由文本或越权字段。',
    inputSchema: {
      type: 'object',
      properties: {
        to: { type: 'string', description: '目标职位名（roster 成员名）' },
        type: { type: 'string', description: '信件类型枚举，需与 stage 配对合法' },
        stage: { type: 'string', description: '阶段号，如 109' },
        id: { type: 'string', description: '协调编号，如 C349' },
        round: { type: 'string', description: '轮次编号' },
        verdict: { type: 'string', description: '评审结论枚举值' },
        pass: { type: 'string', description: '通过条目汇总' },
        fail: { type: 'string', description: '失败条目汇总' },
        block: { type: 'string', description: '阻塞项汇总' },
        code: { type: 'string', description: '错误码或退出码标识' },
        metric: { type: 'string', description: '度量指标摘要' },
        role: { type: 'string', description: '代发信件的席位角色' },
        wait: { type: 'boolean', description: '等待回信投递完成' },
        nextId: { type: 'boolean', description: 'true 时领取协调编号而非寄信' },
        idempotencyKey: { type: 'string', description: '幂等回执键，同键重试不重复副作用' },
        projectRoot: { type: 'string', description: '项目根目录，缺省按调用方 cwd 解析' },
      },
      additionalProperties: false,
    },
  };
}

function subcliTool() {
  return {
    name: 'codinghub_subcli',
    description: `经统一内核执行 codinghub subcli 子命令并返回 stdout / stderr：${SUBCLI_SUBCOMMANDS_TEXT}；交互式 attach 与内部 _pane 仅限终端。`,
    inputSchema: {
      type: 'object',
      properties: {
        args: {
          type: 'array',
          items: { type: 'string' },
          description: '子命令与参数，如 ["status","--json"] 或 ["spawn","--task","task.md"]',
        },
        projectRoot: { type: 'string', description: '项目根目录，缺省按调用方 cwd 解析' },
        idempotencyKey: { type: 'string', description: '幂等回执键，同键重试不重复副作用' },
        timeoutMs: { type: 'integer', description: '子命令超时毫秒，缺省 120000' },
      },
      required: ['args'],
      additionalProperties: false,
    },
  };
}

export function buildToolCatalog({ position = null, inSubcli = false } = {}) {
  if (inSubcli === true) return [];
  if (position === 'verifier') return [mailReadTool(), sendTool()];
  return [mailReadTool(), sendTool(), subcliTool()];
}

// ---------------------------------------------------------------------------
// 只读配置片段生成（零落盘、零联网）
// ---------------------------------------------------------------------------

function normalizeSnippetRole(role) {
  if (role === null || role === undefined) return null;
  if (typeof role !== 'string') throw new Error(`MCP role 必须是字符串或留空：${String(role)}`);
  const text = role.trim();
  if (!text) return null;
  if (!SNIPPET_ROLES.includes(text)) {
    throw new Error(`MCP role 只支持 leader / supervisor / verifier（或留空）：${text}`);
  }
  return text;
}

function jsonSnippet(engine, snippet) {
  return {
    engine,
    format: 'json',
    snippet,
    content: `${JSON.stringify(snippet, null, 2)}\n`,
  };
}

export function renderMcpConfigSnippet({ engine = 'agy', command = 'codinghub', role = null } = {}) {
  const chosenEngine = typeof engine === 'string' ? engine.trim() : '';
  if (!MCP_SUPPORTED_ENGINES.includes(chosenEngine)) {
    throw new Error(`不支持的 MCP 引擎：${String(engine ?? '')}（允许：${MCP_SUPPORTED_ENGINES.join(' / ')}）`);
  }

  const normalizedRole = normalizeSnippetRole(role);
  const baseCommand = typeof command === 'string' ? command.trim() : '';
  if (!baseCommand) throw new Error('MCP 配置需要非空的启动命令（默认 codinghub）');
  const args = normalizedRole ? ['mcp', '--role', normalizedRole] : ['mcp'];

  if (chosenEngine === 'codex') {
    const argsToml = `[${args.map((item) => JSON.stringify(item)).join(', ')}]`;
    return {
      engine: chosenEngine,
      configPathHint: '~/.codex/config.toml',
      format: 'toml',
      snippet: null,
      content: `[mcp_servers.codinghub]\ncommand = ${JSON.stringify(baseCommand)}\nargs = ${argsToml}\n`,
    };
  }

  if (chosenEngine === 'claude') {
    const rendered = jsonSnippet(chosenEngine, {
      mcpServers: { codinghub: { type: 'stdio', command: baseCommand, args } },
    });
    return { ...rendered, configPathHint: '~/.claude.json' };
  }

  if (chosenEngine === 'opencode') {
    const rendered = jsonSnippet(chosenEngine, {
      mcp: { codinghub: { type: 'local', command: [baseCommand, ...args] } },
    });
    return { ...rendered, configPathHint: 'opencode.json' };
  }

  const hint = chosenEngine === 'agy' ? '~/.gemini/config/mcp_config.json' : 'mcp_config.json';
  const rendered = jsonSnippet(chosenEngine, {
    mcpServers: { codinghub: { command: baseCommand, args } },
  });
  return { ...rendered, configPathHint: hint };
}

// ---------------------------------------------------------------------------
// JSON-RPC 会话
// ---------------------------------------------------------------------------

function toolResponse(id, text, isError) {
  return {
    jsonrpc: '2.0',
    id,
    result: { content: [{ type: 'text', text: String(text ?? '') }], isError: Boolean(isError) },
  };
}

function jsonRpcError(id, code, message) {
  return { jsonrpc: '2.0', id, error: { code, message } };
}

function requireResult(resp) {
  if (resp && resp.ok === true) return resp.result;
  const info = isPlainObject(resp?.error) ? resp.error : {};
  const code = toText(info.code) || 'INTERNAL_ERROR';
  const message = toText(info.message)
    || (code === 'PROTOCOL_UNSUPPORTED' ? PROTOCOL_UNSUPPORTED_FALLBACK : '内核返回失败');
  const err = new Error(message);
  err.code = code;
  throw err;
}

function normalizeSessionRole(role) {
  const text = typeof role === 'string' ? role.trim() : '';
  return SESSION_ROLES.includes(text) ? text : null;
}

export function createMcpSession({
  env = process.env,
  cwd = process.cwd(),
  roleOverride = null,
  rpcCall = callCoreRpc,
  resolveSocketPath = resolveCoreSocketPath,
} = {}) {
  const overrideRole = normalizeSessionRole(roleOverride);
  // undefined 表示尚未解析；null / 角色名表示已缓存结果。
  let cachedPosition = overrideRole ?? undefined;

  const subcliJob = () => toText(env.CODINGHUB_SUBCLI_JOB);

  const buildCaller = () => ({
    pid: process.pid,
    cwd,
    hcTermId: toText(env.HC_TERMINAL_ID) || null,
    subcliJob: subcliJob() || null,
  });

  const call = (socketPath, method, params, timeoutMs) => rpcCall(socketPath, method, params, {
    env,
    caller: buildCaller(),
    timeoutMs,
  });

  async function resolvePosition(socketPath) {
    if (cachedPosition !== undefined) return cachedPosition;
    if (overrideRole) {
      cachedPosition = overrideRole;
      return cachedPosition;
    }
    const sock = socketPath ?? resolveSocketPath(env);
    if (!sock) return null;
    try {
      const resp = await call(sock, 'project.resolve', { projectRoot: null }, PROJECT_RESOLVE_TIMEOUT_MS);
      if (resp && resp.ok === true) {
        const callerObj = resp.result?.caller;
        const rawPos = toText(callerObj?.position);
        const rawRole = toText(callerObj?.role);
        const resolved = rawPos || (rawRole === 'human' ? 'human' : null);
        if (resolved) {
          cachedPosition = resolved;
          return cachedPosition;
        }
      }
    } catch {
      // 瞬时失败绝不缓存 null，允许后续调用重试
    }
    return null;
  }

  function getResolvedPosition() {
    return cachedPosition === undefined ? null : cachedPosition;
  }

  async function handleToolsList(id) {
    if (subcliJob()) {
      return { jsonrpc: '2.0', id, result: { tools: [] } };
    }
    const position = await resolvePosition();
    return { jsonrpc: '2.0', id, result: { tools: buildToolCatalog({ position, inSubcli: false }) } };
  }

  async function callMailRead(id, socketPath, args) {
    const result = requireResult(await call(socketPath, 'mail.read', {
      projectRoot: optionalText(args.projectRoot),
      role: optionalText(args.role),
    }, DEFAULT_RPC_TIMEOUT_MS));
    const output = typeof result?.output === 'string' ? result.output : '';
    return toolResponse(id, output || '(邮箱为空)', false);
  }

  async function callSend(id, socketPath, args) {
    for (const field of SEND_FORBIDDEN_FIELDS) {
      if (Object.prototype.hasOwnProperty.call(args, field)) {
        return toolResponse(id, SEND_FORBIDDEN_TEXT, true);
      }
    }

    if (args.nextId === true) {
      const result = requireResult(await call(socketPath, 'coord.nextId', {
        projectRoot: optionalText(args.projectRoot),
        idempotencyKey: optionalText(args.idempotencyKey),
      }, DEFAULT_RPC_TIMEOUT_MS));
      return toolResponse(id, result?.coordId || '', false);
    }

    const wait = args.wait === true;
    const result = requireResult(await call(socketPath, 'mail.send', {
      to: optionalText(args.to),
      type: optionalText(args.type),
      stage: optionalScalar(args.stage),
      id: optionalScalar(args.id),
      round: optionalScalar(args.round),
      verdict: optionalScalar(args.verdict),
      pass: optionalScalar(args.pass),
      fail: optionalScalar(args.fail),
      block: optionalScalar(args.block),
      code: optionalScalar(args.code),
      metric: optionalScalar(args.metric),
      role: optionalScalar(args.role),
      wait,
      idempotencyKey: optionalText(args.idempotencyKey),
      projectRoot: optionalText(args.projectRoot),
    }, wait ? DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS : DEFAULT_RPC_TIMEOUT_MS));
    const output = typeof result?.output === 'string' ? result.output : '';
    return toolResponse(id, output || JSON.stringify(result ?? null), false);
  }

  async function callSubcli(id, socketPath, args) {
    const rawArgs = Array.isArray(args.args) ? args.args : null;
    if (!rawArgs || rawArgs.length === 0 || rawArgs.some((item) => typeof item !== 'string')) {
      return toolResponse(id, SUBCLI_ARGS_TEXT, true);
    }
    const subArgs = rawArgs.slice();
    if (SUBCLI_BLOCKED_SUBCOMMANDS.includes(subArgs[0])) {
      return toolResponse(id, SUBCLI_INTERACTIVE_TEXT, true);
    }

    const position = await resolvePosition(socketPath);
    if (position === 'verifier') {
      return toolResponse(id, SUBCLI_VERIFIER_TEXT, true);
    }
    if (!position) {
      return toolResponse(id, '无法确认当前席位身份（project.resolve 不可用或未映射），已按 Fail-Closed 策略拒绝执行 subcli。', true);
    }

    const requested = Number(args.timeoutMs);
    const opsTimeoutMs = Number.isFinite(requested) && requested > 0 ? Math.floor(requested) : DEFAULT_OPS_TIMEOUT_MS;
    const rpcTimeoutMs = Math.max(DEFAULT_OPS_TIMEOUT_MS, (Number(args.timeoutMs) || 0) + 10_000);

    const result = requireResult(await call(socketPath, 'ops.exec', {
      op: 'subcli',
      args: subArgs,
      projectRoot: optionalText(args.projectRoot),
      idempotencyKey: optionalText(args.idempotencyKey),
      timeoutMs: opsTimeoutMs,
    }, rpcTimeoutMs));

    const stdout = typeof result?.stdout === 'string' ? result.stdout : '';
    const stderr = typeof result?.stderr === 'string' ? result.stderr : '';
    const parts = [];
    if (stdout.trim()) parts.push(stdout.replace(/\s+$/, ''));
    if (stderr.trim()) parts.push(stderr.replace(/\s+$/, ''));
    return toolResponse(id, parts.length ? parts.join('\n') : '(无输出)', result?.exitCode !== 0);
  }

  async function handleToolsCall(id, params) {
    const name = typeof params?.name === 'string' ? params.name : '';
    if (!TOOL_NAMES.includes(name)) {
      return jsonRpcError(id, -32602, `Unknown tool: ${name || String(params?.name ?? '')}`);
    }
    if (subcliJob()) {
      return toolResponse(id, SUBCLI_FORBIDDEN_TEXT, true);
    }
    const socketPath = resolveSocketPath(env);
    if (!socketPath) {
      return toolResponse(id, CORE_UNAVAILABLE_TEXT, true);
    }

    const args = isPlainObject(params.arguments) ? params.arguments : {};
    try {
      if (name === 'codinghub_mail_read') return await callMailRead(id, socketPath, args);
      if (name === 'codinghub_send') return await callSend(id, socketPath, args);
      return await callSubcli(id, socketPath, args);
    } catch (err) {
      const code = toText(err?.code) || 'INTERNAL_ERROR';
      const message = toText(err?.message)
        || (code === 'PROTOCOL_UNSUPPORTED' ? PROTOCOL_UNSUPPORTED_FALLBACK : String(err));
      return toolResponse(id, `[${code}] ${message}`, true);
    }
  }

  async function handleMessage(msg) {
    if (!isPlainObject(msg)) return jsonRpcError(null, -32600, 'Invalid Request');
    if (msg.id === undefined) return null;
    const id = msg.id ?? null;
    if (typeof msg.method !== 'string') return jsonRpcError(id, -32600, 'Invalid Request');

    const method = msg.method;
    if (method === 'notifications/initialized') return null;
    if (method === 'initialize') {
      const requested = toText(msg.params?.protocolVersion);
      const protocolVersion = MCP_PROTOCOL_VERSIONS.includes(requested) ? requested : DEFAULT_PROTOCOL_VERSION;
      return {
        jsonrpc: '2.0',
        id,
        result: {
          protocolVersion,
          capabilities: { tools: { listChanged: false } },
          serverInfo: { ...SERVER_INFO },
        },
      };
    }
    if (method === 'ping') return { jsonrpc: '2.0', id, result: {} };
    if (method === 'tools/list') return await handleToolsList(id);
    if (method === 'tools/call') return await handleToolsCall(id, msg.params);
    return jsonRpcError(id, -32601, `Method not found: ${method}`);
  }

  return { handleMessage, getResolvedPosition };
}

// ---------------------------------------------------------------------------
// stdio 传输层：逐行解析、按收包顺序串行处理、只输出单行 JSON 帧
// ---------------------------------------------------------------------------

export async function runMcpStdioServer({
  input = process.stdin,
  output = process.stdout,
  errOutput = process.stderr,
  env = process.env,
  cwd = process.cwd(),
  roleOverride = null,
  rpcCall = callCoreRpc,
  resolveSocketPath = resolveCoreSocketPath,
} = {}) {
  const session = createMcpSession({ env, cwd, roleOverride, rpcCall, resolveSocketPath });

  const writeFrame = (value) => {
    try {
      output.write(`${JSON.stringify(value)}\n`);
    } catch (err) {
      errOutput.write(`codinghub mcp: 响应帧写出失败：${err?.message || String(err)}\n`);
    }
  };
  output.on?.('error', (err) => {
    errOutput.write(`codinghub mcp: 输出流异常：${err?.message || String(err)}\n`);
  });

  let buffer = '';
  let queue = Promise.resolve();

  const enqueue = (task) => {
    queue = queue.then(task).catch((err) => {
      errOutput.write(`codinghub mcp: 请求处理异常：${err?.message || String(err)}\n`);
    });
  };

  const enqueueLine = (line) => {
    const text = line.replace(/\r$/, '').trim();
    if (!text) return;
    let msg;
    try {
      msg = JSON.parse(text);
    } catch {
      // 解析错误同样入队，保证响应帧顺序与收包顺序一致。
      enqueue(() => { writeFrame(jsonRpcError(null, -32700, 'Parse error')); });
      return;
    }
    enqueue(async () => {
      let resp = null;
      try {
        resp = await session.handleMessage(msg);
      } catch (err) {
        errOutput.write(`codinghub mcp: 处理请求失败：${err?.message || String(err)}\n`);
        if (isPlainObject(msg) && msg.id !== undefined) {
          resp = jsonRpcError(msg.id ?? null, -32603, 'Internal error');
        }
      }
      if (resp !== null && resp !== undefined) writeFrame(resp);
    });
  };

  return new Promise((resolvePromise) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      queue.then(() => resolvePromise(0));
    };

    input.setEncoding?.('utf8');
    input.on?.('data', (chunk) => {
      buffer += typeof chunk === 'string' ? chunk : String(chunk);
      let newlineIdx = buffer.indexOf('\n');
      while (newlineIdx !== -1) {
        const line = buffer.slice(0, newlineIdx);
        buffer = buffer.slice(newlineIdx + 1);
        enqueueLine(line);
        newlineIdx = buffer.indexOf('\n');
      }
    });
    input.on?.('end', () => {
      if (buffer.trim()) enqueueLine(buffer);
      buffer = '';
      finish();
    });
    input.on?.('error', (err) => {
      errOutput.write(`codinghub mcp: 输入流异常：${err?.message || String(err)}\n`);
      finish();
    });
    input.on?.('close', () => {
      if (buffer.trim()) enqueueLine(buffer);
      buffer = '';
      finish();
    });
    input.resume?.();
    if (input.readableEnded === true) finish();
  });
}

// ---------------------------------------------------------------------------
// 直接运行入口（被 import 时零副作用）
// ---------------------------------------------------------------------------

const HELP_TEXT = [
  '用法：codinghub mcp [--role <leader|supervisor|verifier>]',
  '',
  '在 stdin/stdout 上提供原生 MCP（JSON-RPC 2.0）工具服务，全部请求经统一内核 codinghub-core.sock 执行。',
  '',
  '选项：',
  '  --role <r>    显式指定席位身份（leader / supervisor / verifier），缺省自动解析',
  '  -h, --help    显示本帮助（零连接）',
  '',
  '配置片段（只读打印，不写盘）：',
  '  codinghub mcp --print-config --engine <agy|claude|codex|opencode|generic> [--role <r>]',
  '',
].join('\n');

async function runMain(argv, env) {
  const args = Array.isArray(argv) ? argv.slice() : [];
  let roleOverride = null;
  let engine = 'agy';
  let printConfig = false;

  for (let i = 0; i < args.length; i += 1) {
    const token = String(args[i] ?? '');
    if (token === '-h' || token === '--help') {
      process.stdout.write(HELP_TEXT);
      return 0;
    }
    if (token === '--print-config') {
      printConfig = true;
      continue;
    }
    if (token === '--role' || token.startsWith('--role=')) {
      const raw = token === '--role' ? args[i + 1] : token.slice('--role='.length);
      const role = normalizeSessionRole(raw);
      if (!role || !SNIPPET_ROLES.includes(role)) {
        process.stderr.write('codinghub mcp: --role 需要 leader / supervisor / verifier 之一\n');
        return 2;
      }
      roleOverride = role;
      if (token === '--role') i += 1;
      continue;
    }
    if (token === '--engine' || token.startsWith('--engine=')) {
      const raw = token === '--engine' ? args[i + 1] : token.slice('--engine='.length);
      const value = toText(raw);
      if (!MCP_SUPPORTED_ENGINES.includes(value)) {
        process.stderr.write(`codinghub mcp: --engine 需要 ${MCP_SUPPORTED_ENGINES.join(' / ')} 之一\n`);
        return 2;
      }
      engine = value;
      if (token === '--engine') i += 1;
      continue;
    }
    process.stderr.write(`codinghub mcp: 未知参数：${token}（运行 codinghub mcp --help 查看用法）\n`);
    return 2;
  }

  if (printConfig) {
    try {
      process.stdout.write(renderMcpConfigSnippet({ engine, role: roleOverride }).content);
      return 0;
    } catch (err) {
      process.stderr.write(`codinghub mcp: ${err?.message || String(err)}\n`);
      return 2;
    }
  }

  return await runMcpStdioServer({ env, roleOverride });
}

const IS_MAIN = (() => {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    try {
      return resolve(process.argv[1]) === fileURLToPath(import.meta.url);
    } catch {
      return false;
    }
  }
})();

if (IS_MAIN) {
  runMain(process.argv.slice(2), process.env)
    .then((code) => { process.exitCode = code; })
    .catch((err) => {
      process.stderr.write(`codinghub mcp: 未捕获异常：${err?.message || String(err)}\n`);
      process.exitCode = 1;
    });
}
