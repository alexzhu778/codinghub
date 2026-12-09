#!/usr/bin/env node
// CodingHub 全局极薄 CLI 壳（codinghub / 短别名 chub）
// 零业务逻辑、仅导入 Node 内建模块（异步 spawn 仅用于 subcli attach 本地 TTY 透传，零同步子进程）；
// 本地先做 --help 与参数校验，合法后再经 UDS NDJSON 调用统一内核。

import { spawn } from 'node:child_process';
import { readFileSync, realpathSync } from 'node:fs';
import net from 'node:net';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const DEFAULT_RETRY_DELAYS_MS = Object.freeze([150, 300, 600, 900, 1200]);
export const DEFAULT_RPC_TIMEOUT_MS = 15_000;
export const DEFAULT_OPS_TIMEOUT_MS = 120_000;
export const DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS = 660_000;

export const ERROR_EXIT_MAP = Object.freeze({
  INVALID_PARAMS: 2,
  UNKNOWN_METHOD: 2,
  SUBCLI_FORBIDDEN: 2,
  IDEMPOTENCY_CONFLICT: 2,
  PROJECT_NOT_FOUND: 3,
  ROLE_UNMAPPED: 3,
  CORE_UNAVAILABLE: 3,
  PROTOCOL_UNSUPPORTED: 3,
  MAIL_DEAD: 4,
  NO_MATCH: 4,
  OPS_FAILED: 4,
  NOT_FOUND: 1,
  INTERNAL_ERROR: 1,
});

export const COMMAND_SPECS = Object.freeze({
  status: Object.freeze({
    usage: 'codinghub status [--json]',
    summary: '查看内核 RPC 服务与 herdr 长连接健康态',
    method: 'core.health',
    options: ['--json'],
  }),
  resolve: Object.freeze({
    usage: 'codinghub resolve [--json] [--project-root <dir>]',
    summary: '自动解析当前调用方归属项目与席位身份',
    method: 'project.resolve',
    options: ['--json', '--project-root'],
  }),
  who: Object.freeze({
    usage: 'codinghub who [--json] [--project-root <dir>]',
    summary: '列出项目成员花名册与实时忙闲态（effectiveState）',
    method: 'who.list',
    options: ['--json', '--project-root'],
  }),
  'hc ls': Object.freeze({
    usage: 'codinghub hc ls [--all] [--json] [--project-root <dir>]',
    summary: '从内核快照列出 herdr 终端及实时态',
    method: 'hc.list',
    options: ['--all', '--json', '--project-root'],
  }),
  'hc get': Object.freeze({
    usage: 'codinghub hc get <term> [--json] [--project-root <dir>]',
    summary: '查询指定 herdr 终端详情',
    method: 'hc.get',
    options: ['--json', '--project-root'],
    positional: 'terminal',
  }),
  'mail read': Object.freeze({
    usage: 'codinghub mail read [--role <role>] [--json] [--project-root <dir>]',
    summary: '读取当前席位（或宿主机指定角色）未读邮局信件',
    method: 'mail.read',
    options: ['--role', '--json', '--project-root'],
  }),
  'mail list': Object.freeze({
    usage: 'codinghub mail list [--json] [--project-root <dir>]',
    summary: '查看项目邮局队列、已投递与死信清单',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail recall': Object.freeze({
    usage: 'codinghub mail recall <id> [--project-root <dir>]',
    summary: '撤回排队中的非在途邮局信件',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail retry': Object.freeze({
    usage: 'codinghub mail retry <id> [--project-root <dir>]',
    summary: '重置卡信计数并立即重新进入投递',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail requeue': Object.freeze({
    usage: 'codinghub mail requeue <id> [--project-root <dir>]',
    summary: '将死信重新放回待投队列',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  send: Object.freeze({
    usage: 'codinghub send <to> --type <t> [...] | --next-id',
    summary: '原子领取协调编号或按协议投递邮局信件（支持幂等键）',
    method: 'mail.send',
  }),
  read: Object.freeze({
    usage: 'codinghub read <category> [selector] [--latest N]',
    summary: '按类别/编号/最近 N 行读取项目 ledger 台账',
    method: 'ledger.read',
  }),
  subcli: Object.freeze({
    usage: 'codinghub subcli <subcmd> [args...]',
    summary: '管理 subcli 隔离任务（attach 透传本地 TTY，其余走内核）',
    method: 'ops.exec',
    op: 'subcli',
  }),
  rotate: Object.freeze({
    usage: 'codinghub rotate <args...>',
    summary: '执行会话新生（--prepare / --exec / --complete 等）',
    method: 'ops.exec',
    op: 'rotate',
  }),
  revive: Object.freeze({
    usage: 'codinghub revive <args...>',
    summary: '按花名册配置复活离线席位会话',
    method: 'ops.exec',
    op: 'revive',
  }),
  watchdog: Object.freeze({
    usage: 'codinghub watchdog [tick|start|stop] [args...]',
    summary: '触发看门狗单次巡检或启停项目看门狗',
    method: 'ops.exec',
    op: 'watchdog',
  }),
  'seat-env': Object.freeze({
    usage: 'codinghub seat-env [args...]',
    summary: '查看或校验在职席位账户环境配置',
    method: 'ops.exec',
    op: 'seat-env',
  }),
  mcp: Object.freeze({
    usage: 'codinghub mcp [config] [选项]',
    summary: '启动原生 MCP stdio 服务或打印便携 MCP 客户端配置片段',
    method: 'mcp.stdio',
  }),
  schedule: Object.freeze({
    usage: 'codinghub schedule <list|add|enable|disable|run|delete> [选项]',
    summary: '管理项目计划任务（单次定时/倒计时、每天/每周/每月循环发信）',
    method: 'schedule.list',
  }),
  version: Object.freeze({
    usage: 'codinghub version [--json]',
    summary: '显示 CodingHub 版本号（离线可用）',
    method: 'local.version',
    options: ['--json'],
  }),
});

const MCP_ALLOWED_ROLES = new Set(['leader', 'supervisor', 'verifier']);

const SEND_VALUE_FLAGS = new Set([
  '--from', '--type', '--stage', '--id', '--round', '--verdict',
  '--pass', '--fail', '--block', '--code', '--metric', '--role',
  '--project-root', '--bound-native-id', '--idempotency-key', '--wait-timeout-ms',
]);

const SEND_BOOL_FLAGS = new Set([
  '--wait', '--clear-draft', '--force', '--bypass-rotate-queue',
  '--next-id', '--session-scoped', '--urgent', '--json',
]);

/**
 * 与 L3 rpc-server 逐字同口径解析内核 UDS 路径。
 * 测试态（CODINGHUB_TEST=1）未显式设置 CODINGHUB_CORE_SOCK 时返回 null，绝不连宿主机真实 socket。
 */
export function resolveCoreSocketPath(env = process.env) {
  const explicit = String(env.CODINGHUB_CORE_SOCK ?? '').trim();
  if (explicit) return explicit;
  if (String(env.CODINGHUB_TEST ?? '').trim() === '1') return null;
  const uid = typeof process.getuid === 'function' ? process.getuid() : 1000;
  const runtimeDir = String(env.XDG_RUNTIME_DIR ?? '').trim() || `/run/user/${uid}`;
  return join(runtimeDir, 'codinghub-core.sock');
}

export function readCliVersion() {
  try {
    const pkgPath = resolve(dirname(fileURLToPath(import.meta.url)), '..', 'initializer', 'package.json');
    const pkg = JSON.parse(readFileSync(pkgPath, 'utf8'));
    const ver = typeof pkg?.version === 'string' ? pkg.version.trim() : '';
    return ver || 'unknown';
  } catch {
    return 'unknown';
  }
}

export function formatTopHelp() {
  const rows = Object.values(COMMAND_SPECS).map((s) => `  ${s.usage.padEnd(56)} ${s.summary}`);
  return [
    'CodingHub CLI (codinghub / 短别名 chub) — 统一内核极薄客户端',
    '',
    '用法：codinghub <命令> [选项]',
    '',
    '命令：',
    ...rows,
    '',
    '全局选项：',
    '  -h, --help                                               显示本帮助（零连接）',
    '  -v, --version                                            显示 CodingHub 版本号（离线可用，支持 --json）',
    '  --json                                                   以 JSON 格式输出（原生命令）或透传至目标脚本',
    '  --project-root <dir>                                     显式指定项目根目录',
    '  --idempotency-key <key>                                  写操作幂等回执键（同键重试防重复副作用）',
    '',
    '环境变量：',
    '  CODINGHUB_CORE_SOCK                                      覆盖内核 UDS 路径',
    '  CODINGHUB_TEST=1                                         测试隔离态：未设 CODINGHUB_CORE_SOCK 时拒绝连宿主机（exit 3）',
    '  CHUB_CONNECT_RETRIES                                     断线重连次数上限（默认 5，设 0 立即失败）',
    '',
  ].join('\n');
}

export function formatCommandHelp(key) {
  const spec = COMMAND_SPECS[key];
  if (!spec) return formatTopHelp();
  const extra = [];
  if (key === 'send') {
    extra.push('说明：');
    extra.push('  codinghub send --next-id [--idempotency-key <k>] [--json] [--project-root <dir>]');
    extra.push('  codinghub send <to> --type <枚举> [--stage NNN | --id C### | --round R1|R2 ...] [--wait] [--idempotency-key <k>] [--json]');
    extra.push('  宿主机 human 特权：codinghub send <to> "<消息>" [--from <role>] [--wait] [--bypass-rotate-queue]');
  } else if (key === 'read') {
    extra.push('类别白名单：tasks log decisions gotchas issues params experiments research roster');
    extra.push('选项：[selector] 与 [--latest N] 互斥；支持 [--json] [--project-root <dir>]');
  } else if (key === 'subcli') {
    extra.push('子命令：spawn / list / status / tail / wait / resume / cancel / merge / rollback / discard / adopt / gc / attach');
    extra.push('说明：attach 在本地直连交互 TTY；其余子命令经内核 ops.exec 调用全局 scripts/subcli.mjs');
    extra.push('可选顶层选项：[--project-root <dir>] [--idempotency-key <k>] [--timeout-ms <ms>]');
  } else if (key === 'watchdog') {
    extra.push('子命令：tick（单次巡检，自动带 --tick）| start（启动）| stop（停止）');
    extra.push('可选顶层选项：[--project-root <dir>] [--idempotency-key <k>] [--timeout-ms <ms>]');
  } else if (key === 'mcp') {
    extra.push('用法：');
    extra.push('  codinghub mcp [--role <leader|supervisor|verifier>]');
    extra.push('  codinghub mcp config [--engine agy|claude|codex|opencode|generic] [--command <bin>] [--role <leader|supervisor|verifier>] [--json]');
    extra.push('说明：不带 config 时启动 stdio JSON-RPC 2.0 MCP 服务（经 codinghub-core.sock 同源转发）；');
    extra.push('      mcp config 仅只读打印目标引擎配置片段，绝不修改磁盘上的任何配置文件。');
  } else if (key === 'schedule') {
    extra.push('子命令：');
    extra.push('  codinghub schedule list [--json] [--project-root <dir>]');
    extra.push('  codinghub schedule add --name <名> --to <席位> --message <内容> <触发参数> [--id <已有id>] [--disabled] [--json] [--project-root <dir>]');
    extra.push('  codinghub schedule enable <id> [--json] [--project-root <dir>]');
    extra.push('  codinghub schedule disable <id> [--json] [--project-root <dir>]');
    extra.push('  codinghub schedule run <id> [--json] [--project-root <dir>]');
    extra.push('  codinghub schedule delete <id> [--json] [--project-root <dir>]');
    extra.push('触发参数（五选一，互斥必填）：');
    extra.push('  --at "YYYY-MM-DD HH:MM"                                  单次定点（支持 YYYY-MM-DD HH:MM 或 ISO8601）');
    extra.push('  --after <Nm|Nh|NhMm>                                     单次倒计时（如 30m、2h、1h30m，1..525600 分钟）');
    extra.push('  --daily HH:MM                                            每天定时（如 09:00）');
    extra.push('  --weekly <days>@HH:MM                                    每周定时（如 mon,wed,fri@09:30 或 1,3,5@09:30）');
    extra.push('  --monthly <DD>@HH:MM                                     每月定时（如 15@09:00，DD 范围 1..31）');
    extra.push('示例：');
    extra.push('  codinghub schedule list --json');
    extra.push('  codinghub schedule add --name "早会提醒" --to leader --message "检查阶段进度" --daily 09:30');
    extra.push('  codinghub schedule add --name "半小时复盘" --to supervisor --message "汇报进展" --after 30m');
    extra.push('  codinghub schedule add --name "周报汇总" --to leader --message "整理本周进展" --weekly mon,fri@18:00');
    extra.push('  codinghub schedule add --name "月度巡检" --to leader --message "复核版本状态" --monthly 1@10:00');
    extra.push('  codinghub schedule add --name "定点提醒" --to supervisor --message "提交验证结果" --at "2026-12-31 15:00"');
    extra.push('  codinghub schedule enable sch-001');
    extra.push('  codinghub schedule disable sch-001');
    extra.push('  codinghub schedule run sch-001 --json');
    extra.push('  codinghub schedule delete sch-001');
  } else if (spec.method === 'ops.exec') {
    extra.push('可选顶层选项：[--project-root <dir>] [--idempotency-key <k>] [--timeout-ms <ms>]');
  }
  return [
    `用法：${spec.usage}`,
    `说明：${spec.summary}`,
    `RPC 方法：${spec.method}${spec.op ? ` (op: ${spec.op})` : ''}`,
    ...extra,
    '',
  ].join('\n');
}

function formatGroupHelp(group) {
  const prefix = `${group} `;
  const specs = Object.entries(COMMAND_SPECS)
    .filter(([k]) => k.startsWith(prefix))
    .map(([, s]) => `  ${s.usage.padEnd(56)} ${s.summary}`);
  return [
    `用法：codinghub ${group} <子命令> [选项]`,
    '',
    '子命令：',
    ...specs,
    '',
  ].join('\n');
}

function splitFlagToken(token, rest, idx) {
  const eq = token.indexOf('=');
  if (eq !== -1) {
    return { flag: token.slice(0, eq), value: token.slice(eq + 1), nextIdx: idx, hasInline: true };
  }
  if (idx + 1 >= rest.length) {
    return { flag: token, value: null, nextIdx: idx, hasInline: false };
  }
  return { flag: token, value: rest[idx + 1], nextIdx: idx + 1, hasInline: false };
}

/**
 * 为 ops.exec 透传命令抽取顶层控制旗标（--project-root / --idempotency-key / --timeout-ms），
 * 其余全部参数（含目标脚本原生 --json / --all / --tick 等）原样保留。
 */
function extractOpsTopFlags(rest) {
  let projectRoot = null;
  let idempotencyKey = null;
  let timeoutMs = null;
  const forwardArgs = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: '--project-root 缺少路径参数' };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--idempotency-key' || token.startsWith('--idempotency-key=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: '--idempotency-key 缺少键值参数' };
      }
      idempotencyKey = value.trim();
      i = nextIdx;
      continue;
    }
    if (token === '--timeout-ms' || token.startsWith('--timeout-ms=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: '--timeout-ms 缺少毫秒数参数' };
      }
      const parsed = Number.parseInt(value.trim(), 10);
      if (!Number.isFinite(parsed) || parsed <= 0 || String(parsed) !== value.trim()) {
        return { error: `--timeout-ms 必须为正整数：${value}` };
      }
      timeoutMs = parsed;
      i = nextIdx;
      continue;
    }
    forwardArgs.push(token);
  }

  return { projectRoot, idempotencyKey, timeoutMs, forwardArgs };
}

function parseSendArgs(rest) {
  if (rest.length === 0 || rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('send') };
  }

  const opts = {
    wait: false,
    clearDraft: false,
    force: false,
    bypassRotateQueue: false,
    sessionScoped: false,
    urgent: false,
    nextId: false,
    json: false,
  };
  const pos = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (SEND_BOOL_FLAGS.has(token)) {
      if (token === '--wait') opts.wait = true;
      else if (token === '--clear-draft') opts.clearDraft = true;
      else if (token === '--force') opts.force = true;
      else if (token === '--bypass-rotate-queue') opts.bypassRotateQueue = true;
      else if (token === '--session-scoped') opts.sessionScoped = true;
      else if (token === '--urgent') opts.urgent = true;
      else if (token === '--next-id') opts.nextId = true;
      else if (token === '--json') opts.json = true;
      continue;
    }

    const eq = token.indexOf('=');
    const flagName = eq !== -1 ? token.slice(0, eq) : token;
    if (SEND_VALUE_FLAGS.has(flagName)) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null) {
        return { kind: 'error', exitCode: 2, message: `${flagName} 缺少参数值` };
      }
      if (!value.trim()) {
        return { kind: 'error', exitCode: 2, message: `${flagName} 参数值不能为空` };
      }
      if (flagName !== '--project-root' && value.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `${flagName} 参数值不能以 '-' 开头（防旗标注入）：${value}` };
      }
      i = nextIdx;
      const camelKey = flagName.slice(2).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      if (flagName === '--project-root') {
        opts.projectRoot = resolve(value.trim());
      } else if (flagName === '--wait-timeout-ms') {
        const ms = Number.parseInt(value.trim(), 10);
        if (!Number.isFinite(ms) || ms <= 0 || String(ms) !== value.trim()) {
          return { kind: 'error', exitCode: 2, message: `--wait-timeout-ms 必须为正整数：${value}` };
        }
        opts.waitTimeoutMs = ms;
      } else {
        opts[camelKey] = value.trim();
      }
      continue;
    }

    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub send --help 查看用法）` };
    }
    pos.push(token);
  }

  if (opts.nextId) {
    if (pos.length > 0) {
      return { kind: 'error', exitCode: 2, message: `--next-id 不接受多余参数：${pos.join(' ')}` };
    }
    return {
      kind: 'run',
      cmdKey: 'send --next-id',
      method: 'coord.nextId',
      params: {
        projectRoot: opts.projectRoot ?? null,
        idempotencyKey: opts.idempotencyKey ?? null,
      },
      json: opts.json,
    };
  }

  const [to, ...freeText] = pos;
  if (!to) {
    return { kind: 'error', exitCode: 2, message: '缺少目标职位（用法：codinghub send <to> --type <枚举> [...] 或 codinghub send --next-id）' };
  }

  const waitTimeoutMs = opts.waitTimeoutMs ?? null;
  const rpcTimeoutMs = opts.wait
    ? Math.max(DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS, (waitTimeoutMs || 600_000) + 60_000)
    : null;

  return {
    kind: 'run',
    cmdKey: 'send',
    method: 'mail.send',
    params: {
      projectRoot: opts.projectRoot ?? null,
      to,
      type: opts.type ?? null,
      stage: opts.stage ?? null,
      id: opts.id ?? null,
      round: opts.round ?? null,
      verdict: opts.verdict ?? null,
      pass: opts.pass ?? null,
      fail: opts.fail ?? null,
      block: opts.block ?? null,
      code: opts.code ?? null,
      metric: opts.metric ?? null,
      role: opts.role ?? null,
      from: opts.from ?? null,
      freeText,
      wait: opts.wait,
      waitTimeoutMs,
      bypassRotateQueue: opts.bypassRotateQueue,
      sessionScoped: opts.sessionScoped,
      boundNativeId: opts.boundNativeId ?? null,
      urgent: opts.urgent,
      clearDraft: opts.clearDraft,
      force: opts.force,
      idempotencyKey: opts.idempotencyKey ?? null,
    },
    json: opts.json,
    rpcTimeoutMs,
  };
}

function parseReadArgs(rest) {
  if (rest.length === 0 || rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('read') };
  }

  let projectRoot = null;
  let latest = null;
  let json = false;
  const pos = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--project-root 缺少路径参数' };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--latest' || token.startsWith('--latest=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--latest 缺少正整数参数' };
      }
      const n = Number.parseInt(value.trim(), 10);
      if (!Number.isFinite(n) || n <= 0 || String(n) !== value.trim()) {
        return { kind: 'error', exitCode: 2, message: `--latest 必须为正整数：${value}` };
      }
      latest = n;
      i = nextIdx;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub read --help 查看用法）` };
    }
    pos.push(token);
  }

  if (pos.length === 0) {
    return { kind: 'error', exitCode: 2, message: '缺少台账类别（用法：codinghub read <category> [selector] [--latest N]）' };
  }
  if (pos.length > 2) {
    return { kind: 'error', exitCode: 2, message: `多余参数：${pos.slice(2).join(' ')}` };
  }
  const [category, selector = null] = pos;
  if (selector && latest !== null) {
    return { kind: 'error', exitCode: 2, message: '选择器与 --latest 互斥，不可同时指定' };
  }

  return {
    kind: 'run',
    cmdKey: 'read',
    method: 'ledger.read',
    params: {
      projectRoot,
      category,
      selector,
      latest,
    },
    json,
  };
}

function buildOpsPlan(cmdKey, op, rest, { allowEmpty = false, prependArgs = [] } = {}) {
  if ((!allowEmpty && rest.length === 0) || rest[0] === '-h' || rest[0] === '--help') {
    return { kind: 'help', text: formatCommandHelp(cmdKey) };
  }
  const extracted = extractOpsTopFlags(rest);
  if (extracted.error) {
    return { kind: 'error', exitCode: 2, message: extracted.error };
  }
  const effectiveTimeoutMs = extracted.timeoutMs ?? DEFAULT_OPS_TIMEOUT_MS;
  const args = [...prependArgs, ...extracted.forwardArgs];
  return {
    kind: 'run',
    cmdKey,
    method: 'ops.exec',
    params: {
      projectRoot: extracted.projectRoot,
      op,
      args,
      timeoutMs: effectiveTimeoutMs,
      idempotencyKey: extracted.idempotencyKey,
    },
    json: false,
    rpcTimeoutMs: Math.max(180_000, effectiveTimeoutMs + 15_000),
  };
}

function parseMcpArgs(rest) {
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('mcp') };
  }

  if (rest[0] === 'config') {
    const subRest = rest.slice(1);
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('mcp') };
    }
    let engine = 'agy';
    let command = 'codinghub';
    let role = null;
    let json = false;

    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--engine' || token.startsWith('--engine=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: '--engine 缺少目标引擎参数（可选：agy|claude|codex|opencode|generic）' };
        }
        if (value.startsWith('-')) {
          return { kind: 'error', exitCode: 2, message: `--engine 参数值不能以 '-' 开头：${value}` };
        }
        engine = value.trim();
        i = nextIdx;
        continue;
      }
      if (token === '--command' || token.startsWith('--command=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: '--command 缺少可执行命令名参数' };
        }
        if (value.startsWith('-')) {
          return { kind: 'error', exitCode: 2, message: `--command 参数值不能以 '-' 开头：${value}` };
        }
        command = value.trim();
        i = nextIdx;
        continue;
      }
      if (token === '--role' || token.startsWith('--role=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: '--role 缺少角色参数（可选：leader|supervisor|verifier）' };
        }
        const trimmed = value.trim();
        if (!MCP_ALLOWED_ROLES.has(trimmed)) {
          return { kind: 'error', exitCode: 2, message: `非法 --role 参数：${trimmed}（仅允许 leader|supervisor|verifier）` };
        }
        role = trimmed;
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub mcp --help 查看用法）` };
      }
      return { kind: 'error', exitCode: 2, message: `多余参数：${token}（运行 codinghub mcp --help 查看用法）` };
    }

    return { kind: 'mcp_config', engine, command, role, json };
  }

  let role = null;
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--role' || token.startsWith('--role=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--role 缺少角色参数（可选：leader|supervisor|verifier）' };
      }
      const trimmed = value.trim();
      if (!MCP_ALLOWED_ROLES.has(trimmed)) {
        return { kind: 'error', exitCode: 2, message: `非法 --role 参数：${trimmed}（仅允许 leader|supervisor|verifier）` };
      }
      role = trimmed;
      i = nextIdx;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub mcp --help 查看用法）` };
    }
    return { kind: 'error', exitCode: 2, message: `未知子命令或多余参数：${token}（运行 codinghub mcp --help 查看用法）` };
  }

  return { kind: 'mcp_serve', role };
}

const SCHEDULE_WEEKDAY_MAP = Object.freeze({
  sun: 0,
  '0': 0,
  mon: 1,
  '1': 1,
  tue: 2,
  '2': 2,
  wed: 3,
  '3': 3,
  thu: 4,
  '4': 4,
  fri: 5,
  '5': 5,
  sat: 6,
  '6': 6,
});

function parseScheduleHourMinute(raw) {
  const m = /^(\d{1,2}):(\d{2})$/.exec(String(raw ?? '').trim());
  if (!m) return null;
  const hour = Number.parseInt(m[1], 10);
  const minute = Number.parseInt(m[2], 10);
  if (hour < 0 || hour > 23 || minute < 0 || minute > 59) return null;
  return { hour, minute };
}

function parseScheduleTrigger(flag, rawValue) {
  const trimmed = String(rawValue ?? '').trim();
  if (!trimmed) {
    return { error: `${flag} 参数值不能为空` };
  }

  if (flag === '--at') {
    const m = /^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?(Z|[+-](\d{2}):(\d{2}))?$/.exec(trimmed);
    if (!m) {
      return { error: `非法 --at 时间格式：${trimmed}（期望 "YYYY-MM-DD HH:MM" 或 ISO8601）` };
    }
    const year = Number.parseInt(m[1], 10);
    const month = Number.parseInt(m[2], 10);
    const day = Number.parseInt(m[3], 10);
    const hour = Number.parseInt(m[4], 10);
    const minute = Number.parseInt(m[5], 10);
    const second = m[6] !== undefined ? Number.parseInt(m[6], 10) : 0;
    if (month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59 || second > 59) {
      return { error: `非法 --at 日期或时间：${trimmed}` };
    }
    if (m[9] !== undefined && m[10] !== undefined) {
      const tzHour = Number.parseInt(m[9], 10);
      const tzMinute = Number.parseInt(m[10], 10);
      if (tzHour > 23 || tzMinute > 59) {
        return { error: `非法 --at 时区偏移：${trimmed}` };
      }
    }
    const checkDate = new Date(Date.UTC(year, month - 1, day));
    if (
      checkDate.getUTCFullYear() !== year
      || checkDate.getUTCMonth() + 1 !== month
      || checkDate.getUTCDate() !== day
    ) {
      return { error: `非法 --at 日历日期：${trimmed}` };
    }
    return { trigger: { kind: 'once_at', runAt: trimmed } };
  }

  if (flag === '--after') {
    let delayMinutes = null;
    let m = /^(\d+)m$/i.exec(trimmed);
    if (m) {
      delayMinutes = Number.parseInt(m[1], 10);
    } else if ((m = /^(\d+)h$/i.exec(trimmed))) {
      delayMinutes = Number.parseInt(m[1], 10) * 60;
    } else if ((m = /^(\d+)h(\d+)m$/i.exec(trimmed))) {
      const hours = Number.parseInt(m[1], 10);
      const mins = Number.parseInt(m[2], 10);
      if (mins < 0 || mins > 59) {
        return { error: `非法 --after 倒计时格式：${trimmed}（小时与分钟并用时分钟须在 0..59）` };
      }
      delayMinutes = hours * 60 + mins;
    } else {
      return { error: `非法 --after 倒计时格式：${trimmed}（期望 <Nm>、<Nh> 或 <NhMm>，如 30m、2h、1h30m）` };
    }
    if (!Number.isSafeInteger(delayMinutes) || delayMinutes < 1 || delayMinutes > 525600) {
      return { error: `--after 倒计时须为 1..525600 分钟的整数：${trimmed}` };
    }
    return { trigger: { kind: 'once_delay', delayMinutes } };
  }

  if (flag === '--daily') {
    const hm = parseScheduleHourMinute(trimmed);
    if (!hm) {
      return { error: `非法 --daily 时间格式：${trimmed}（期望 HH:MM，范围 00:00..23:59）` };
    }
    return { trigger: { kind: 'daily', hour: hm.hour, minute: hm.minute } };
  }

  if (flag === '--weekly') {
    const parts = trimmed.split('@');
    if (parts.length !== 2) {
      return { error: `非法 --weekly 格式：${trimmed}（期望 <days>@HH:MM，如 mon,wed@09:30）` };
    }
    const [daysRaw, timeRaw] = parts;
    const hm = parseScheduleHourMinute(timeRaw);
    if (!hm) {
      return { error: `非法 --weekly 时间格式：${trimmed}（期望 HH:MM，范围 00:00..23:59）` };
    }
    if (!daysRaw.trim()) {
      return { error: `非法 --weekly 星期列表：${trimmed}（不能为空）` };
    }
    const weekdaySet = new Set();
    for (const part of daysRaw.split(',')) {
      const tok = part.trim().toLowerCase();
      if (!tok || !Object.prototype.hasOwnProperty.call(SCHEDULE_WEEKDAY_MAP, tok)) {
        return { error: `非法 --weekly 星期项：${part || '(空)'}（仅允许 sun..sat 或 0..6）` };
      }
      weekdaySet.add(SCHEDULE_WEEKDAY_MAP[tok]);
    }
    const weekdays = Array.from(weekdaySet).sort((a, b) => a - b);
    return { trigger: { kind: 'weekly', weekdays, hour: hm.hour, minute: hm.minute } };
  }

  if (flag === '--monthly') {
    const parts = trimmed.split('@');
    if (parts.length !== 2) {
      return { error: `非法 --monthly 格式：${trimmed}（期望 <DD>@HH:MM，如 15@09:00）` };
    }
    const dayRaw = parts[0].trim();
    const hm = parseScheduleHourMinute(parts[1]);
    if (!hm) {
      return { error: `非法 --monthly 时间格式：${trimmed}（期望 HH:MM，范围 00:00..23:59）` };
    }
    if (!/^\d{1,2}$/.test(dayRaw)) {
      return { error: `非法 --monthly 日期：${dayRaw || '(空)'}（须为 1..31 的整数）` };
    }
    const dayOfMonth = Number.parseInt(dayRaw, 10);
    if (dayOfMonth < 1 || dayOfMonth > 31) {
      return { error: `非法 --monthly 日期：${dayRaw}（须为 1..31 的整数）` };
    }
    return { trigger: { kind: 'monthly', dayOfMonth, hour: hm.hour, minute: hm.minute } };
  }

  return { error: `未知触发参数：${flag}` };
}

function parseScheduleAddArgs(subRest) {
  let projectRoot = null;
  let json = false;
  let disabled = false;
  let id = null;
  let name = null;
  let to = null;
  let message = null;
  const triggerSpecs = [];
  const triggerFlags = new Set(['--at', '--after', '--daily', '--weekly', '--monthly']);

  for (let i = 0; i < subRest.length; i += 1) {
    const token = subRest[i];
    if (token === '-h' || token === '--help') {
      return { kind: 'help', text: formatCommandHelp('schedule') };
    }
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--disabled') {
      disabled = true;
      continue;
    }

    const eq = token.indexOf('=');
    const flagName = eq !== -1 ? token.slice(0, eq) : token;

    if (flagName === '--project-root') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--project-root 缺少路径参数' };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (flagName === '--id') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--id 缺少任务编号参数' };
      }
      if (value.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `--id 参数值不能以 '-' 开头：${value}` };
      }
      id = value.trim();
      i = nextIdx;
      continue;
    }
    if (flagName === '--name') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--name 缺少或为空（需 1..80 字符）' };
      }
      const trimmed = value.trim();
      if (trimmed.length > 80) {
        return { kind: 'error', exitCode: 2, message: `--name 长度超出上限（${trimmed.length} > 80 字符）` };
      }
      name = trimmed;
      i = nextIdx;
      continue;
    }
    if (flagName === '--to') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--to 缺少目标席位参数' };
      }
      if (value.startsWith('-') || value.trim().startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `--to 参数值不能以 '-' 开头：${value}` };
      }
      const trimmed = value.trim();
      if (trimmed.toLowerCase() === 'human') {
        return { kind: 'error', exitCode: 2, message: '--to 不允许指向 human，请指定项目内席位（如 leader / supervisor）' };
      }
      to = trimmed;
      i = nextIdx;
      continue;
    }
    if (flagName === '--message') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--message 缺少或为空（需 1..4000 字符）' };
      }
      const trimmed = value.trim();
      if (trimmed.length > 4000) {
        return { kind: 'error', exitCode: 2, message: `--message 长度超出上限（${trimmed.length} > 4000 字符）` };
      }
      message = trimmed;
      i = nextIdx;
      continue;
    }
    if (triggerFlags.has(flagName)) {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: `${flagName} 缺少触发参数值` };
      }
      triggerSpecs.push({ flag: flagName, rawValue: value });
      i = nextIdx;
      continue;
    }

    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub schedule --help 查看用法）` };
    }
    return { kind: 'error', exitCode: 2, message: `多余参数：${token}（运行 codinghub schedule --help 查看用法）` };
  }

  if (!name) {
    return { kind: 'error', exitCode: 2, message: '缺少必填选项 --name <名>（运行 codinghub schedule --help 查看用法）' };
  }
  if (!to) {
    return { kind: 'error', exitCode: 2, message: '缺少必填选项 --to <席位>（运行 codinghub schedule --help 查看用法）' };
  }
  if (!message) {
    return { kind: 'error', exitCode: 2, message: '缺少必填选项 --message <内容>（运行 codinghub schedule --help 查看用法）' };
  }
  if (triggerSpecs.length === 0) {
    return { kind: 'error', exitCode: 2, message: '缺少必填触发选项（须从 --at / --after / --daily / --weekly / --monthly 中选择其一）' };
  }
  if (triggerSpecs.length > 1) {
    return {
      kind: 'error',
      exitCode: 2,
      message: `触发选项互斥，仅允许指定一个（已提供：${triggerSpecs.map((t) => t.flag).join(', ')}）`,
    };
  }

  const parsedTrigger = parseScheduleTrigger(triggerSpecs[0].flag, triggerSpecs[0].rawValue);
  if (parsedTrigger.error) {
    return { kind: 'error', exitCode: 2, message: parsedTrigger.error };
  }

  const task = {
    ...(id ? { id } : {}),
    name,
    to,
    message,
    trigger: parsedTrigger.trigger,
    enabled: !disabled,
  };

  return {
    kind: 'run',
    cmdKey: 'schedule add',
    method: 'schedule.upsert',
    params: {
      projectRoot,
      task,
    },
    json,
  };
}

function parseScheduleArgs(rest) {
  if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
    return { kind: 'help', text: formatCommandHelp('schedule') };
  }

  const sub = rest[0];
  const subRest = rest.slice(1);

  if (sub === 'add') {
    return parseScheduleAddArgs(subRest);
  }

  if (sub === 'list') {
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('schedule') };
    }
    let projectRoot = null;
    let json = false;
    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--project-root' || token.startsWith('--project-root=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: '--project-root 缺少路径参数' };
        }
        projectRoot = resolve(value.trim());
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub schedule --help 查看用法）` };
      }
      return { kind: 'error', exitCode: 2, message: `多余参数：${token}（用法：codinghub schedule list [--json] [--project-root <dir>]）` };
    }
    return {
      kind: 'run',
      cmdKey: 'schedule list',
      method: 'schedule.list',
      params: { projectRoot },
      json,
    };
  }

  if (sub === 'enable' || sub === 'disable' || sub === 'run' || sub === 'delete') {
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('schedule') };
    }
    let projectRoot = null;
    let json = false;
    const positionals = [];
    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--project-root' || token.startsWith('--project-root=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: '--project-root 缺少路径参数' };
        }
        projectRoot = resolve(value.trim());
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub schedule --help 查看用法）` };
      }
      positionals.push(token);
    }

    if (positionals.length === 0) {
      return { kind: 'error', exitCode: 2, message: `缺少必需参数 <id>（用法：codinghub schedule ${sub} <id> [--json] [--project-root <dir>]）` };
    }
    if (positionals.length > 1) {
      return { kind: 'error', exitCode: 2, message: `多余参数：${positionals.slice(1).join(' ')}（用法：codinghub schedule ${sub} <id> [--json] [--project-root <dir>]）` };
    }
    const id = positionals[0].trim();
    if (!id) {
      return { kind: 'error', exitCode: 2, message: '参数 <id> 不能为空' };
    }

    if (sub === 'enable' || sub === 'disable') {
      return {
        kind: 'run',
        cmdKey: `schedule ${sub}`,
        method: 'schedule.toggle',
        params: { projectRoot, id, enabled: sub === 'enable' },
        json,
      };
    }
    if (sub === 'run') {
      return {
        kind: 'run',
        cmdKey: 'schedule run',
        method: 'schedule.runNow',
        params: { projectRoot, id },
        json,
      };
    }
    return {
      kind: 'run',
      cmdKey: 'schedule delete',
      method: 'schedule.delete',
      params: { projectRoot, id },
      json,
    };
  }

  return { kind: 'error', exitCode: 2, message: `未知子命令：codinghub schedule ${sub}（运行 codinghub schedule --help 查看用法）` };
}

function parseVersionArgs(rest) {
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('version') };
  }
  let json = false;
  for (const token of rest) {
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub version --help 查看用法）` };
    }
    return { kind: 'error', exitCode: 2, message: `多余参数：${token}（用法：${COMMAND_SPECS.version.usage}）` };
  }
  return { kind: 'version', json };
}

/**
 * 纯本地命令行参数解析与校验（不触碰网络/socket）。
 */
export function parseCliArgs(argv) {
  const args = Array.isArray(argv) ? [...argv] : [];
  if (args.length === 0 || args[0] === '-h' || args[0] === '--help' || args[0] === 'help') {
    if (args[0] === 'help' && args.length > 1) {
      const k2 = `${args[1]} ${args[2] || ''}`.trim();
      if (COMMAND_SPECS[k2]) return { kind: 'help', text: formatCommandHelp(k2) };
      if (COMMAND_SPECS[args[1]]) return { kind: 'help', text: formatCommandHelp(args[1]) };
      if (args[1] === 'hc' || args[1] === 'mail') return { kind: 'help', text: formatGroupHelp(args[1]) };
    }
    return { kind: 'help', text: formatTopHelp() };
  }

  const head = args[0];

  // 本地版本号查询（离线零连接）
  if (head === '-v' || head === '--version' || head === 'version') {
    return parseVersionArgs(args.slice(1));
  }

  // MCP 原生协议服务与只读配置生成
  if (head === 'mcp') return parseMcpArgs(args.slice(1));

  // 1B 专用与透传命令族
  if (head === 'send') return parseSendArgs(args.slice(1));
  if (head === 'read') return parseReadArgs(args.slice(1));
  if (head === 'schedule') return parseScheduleArgs(args.slice(1));

  if (head === 'subcli') {
    const rest = args.slice(1);
    if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
      return { kind: 'help', text: formatCommandHelp('subcli') };
    }
    if (rest[0] === 'attach') {
      const subRest = rest.slice(1);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp('subcli') };
      }
      const extracted = extractOpsTopFlags(subRest);
      if (extracted.error) return { kind: 'error', exitCode: 2, message: extracted.error };
      return {
        kind: 'subcli_attach',
        projectRoot: extracted.projectRoot,
        attachArgs: extracted.forwardArgs,
      };
    }
    return buildOpsPlan('subcli', 'subcli', rest, { allowEmpty: false });
  }

  if (head === 'rotate') return buildOpsPlan('rotate', 'rotate', args.slice(1), { allowEmpty: false });
  if (head === 'revive') return buildOpsPlan('revive', 'revive', args.slice(1), { allowEmpty: false });
  if (head === 'seat-env') return buildOpsPlan('seat-env', 'seat-env', args.slice(1), { allowEmpty: true });

  if (head === 'watchdog') {
    const rest = args.slice(1);
    if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
      return { kind: 'help', text: formatCommandHelp('watchdog') };
    }
    const sub = rest[0];
    if (sub === 'start') {
      return buildOpsPlan('watchdog', 'watchdog-start', rest.slice(1), { allowEmpty: true });
    }
    if (sub === 'stop') {
      return buildOpsPlan('watchdog', 'watchdog-stop', rest.slice(1), { allowEmpty: true });
    }
    if (sub === 'tick') {
      const subRest = rest.slice(1);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp('watchdog') };
      }
      const hasTickFlag = subRest.includes('--tick');
      return buildOpsPlan('watchdog', 'watchdog', subRest, {
        allowEmpty: true,
        prependArgs: hasTickFlag ? [] : ['--tick'],
      });
    }
    return buildOpsPlan('watchdog', 'watchdog', rest, { allowEmpty: false });
  }

  // mail 组：mail read 走原生 mail.read，mail list|recall|retry|requeue 走 ops.exec(mail-admin)
  if (head === 'mail') {
    if (args.length === 1 || args[1] === '-h' || args[1] === '--help') {
      return { kind: 'help', text: formatGroupHelp('mail') };
    }
    const sub = args[1];
    if (sub === 'list' || sub === 'recall' || sub === 'retry' || sub === 'requeue') {
      const subRest = args.slice(2);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp(`mail ${sub}`) };
      }
      return buildOpsPlan(`mail ${sub}`, 'mail-admin', subRest, {
        allowEmpty: true,
        prependArgs: [sub],
      });
    }
    if (sub !== 'read') {
      return { kind: 'error', exitCode: 2, message: `未知子命令：codinghub mail ${sub}（运行 codinghub mail --help 查看用法）` };
    }
  }

  // 1A 原生命令解析（status / resolve / who / hc ls / hc get / mail read）
  let cmdKey = null;
  let rest = [];

  if (head === 'hc' || head === 'mail') {
    if (args.length === 1 || args[1] === '-h' || args[1] === '--help') {
      return { kind: 'help', text: formatGroupHelp(head) };
    }
    const candidate = `${head} ${args[1]}`;
    if (!COMMAND_SPECS[candidate]) {
      return { kind: 'error', exitCode: 2, message: `未知子命令：codinghub ${head} ${args[1]}（运行 codinghub ${head} --help 查看用法）` };
    }
    cmdKey = candidate;
    rest = args.slice(2);
  } else if (COMMAND_SPECS[head]) {
    cmdKey = head;
    rest = args.slice(1);
  } else {
    return { kind: 'error', exitCode: 2, message: `未知命令：${head}（运行 codinghub --help 查看用法）` };
  }

  const spec = COMMAND_SPECS[cmdKey];
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp(cmdKey) };
  }

  const allowed = new Set(spec.options || []);
  const params = {};
  let json = false;
  const positionals = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--all') {
      if (!allowed.has('--all')) {
        return { kind: 'error', exitCode: 2, message: `命令 ${cmdKey} 不支持选项 --all` };
      }
      params.all = true;
      continue;
    }
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      if (!allowed.has('--project-root')) {
        return { kind: 'error', exitCode: 2, message: `命令 ${cmdKey} 不支持选项 --project-root` };
      }
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--project-root 缺少路径参数' };
      }
      params.projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--role' || token.startsWith('--role=')) {
      if (!allowed.has('--role')) {
        return { kind: 'error', exitCode: 2, message: `命令 ${cmdKey} 不支持选项 --role` };
      }
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: '--role 缺少角色名参数' };
      }
      params.role = value.trim();
      i = nextIdx;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: `未知选项：${token}（运行 codinghub ${cmdKey} --help 查看用法）` };
    }
    positionals.push(token);
  }

  if (spec.positional) {
    if (positionals.length === 0) {
      return { kind: 'error', exitCode: 2, message: `缺少必需参数 <${spec.positional}>（用法：${spec.usage}）` };
    }
    if (positionals.length > 1) {
      return { kind: 'error', exitCode: 2, message: `多余参数：${positionals.slice(1).join(' ')}（用法：${spec.usage}）` };
    }
    params[spec.positional] = positionals[0];
  } else if (positionals.length > 0) {
    return { kind: 'error', exitCode: 2, message: `多余参数：${positionals.join(' ')}（用法：${spec.usage}）` };
  }

  return { kind: 'run', cmdKey, method: spec.method, params, json };
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function resolveRetryDelays(env = process.env) {
  const raw = env.CHUB_CONNECT_RETRIES;
  if (raw === undefined || raw === null || String(raw).trim() === '') {
    return [...DEFAULT_RETRY_DELAYS_MS];
  }
  const n = Number.parseInt(String(raw).trim(), 10);
  if (!Number.isFinite(n) || n <= 0) return [];
  const out = [];
  for (let i = 0; i < n; i += 1) {
    out.push(DEFAULT_RETRY_DELAYS_MS[Math.min(i, DEFAULT_RETRY_DELAYS_MS.length - 1)]);
  }
  return out;
}

function singleUdsRpc(socketPath, reqObj, timeoutMs) {
  return new Promise((resolvePromise, rejectPromise) => {
    let settled = false;
    let connected = false;
    let buf = '';
    const sock = net.createConnection({ path: socketPath });

    const done = (err, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try { sock.destroy(); } catch { /* ignore */ }
      if (err) rejectPromise(err);
      else resolvePromise(value);
    };

    const timer = setTimeout(() => {
      const err = new Error(`请求内核超时（${timeoutMs}ms）`);
      err.code = 'ETIMEDOUT';
      err.phase = connected ? 'rpc' : 'connect';
      done(err);
    }, timeoutMs);

    sock.setEncoding('utf8');
    sock.on('connect', () => {
      connected = true;
      sock.write(`${JSON.stringify(reqObj)}\n`);
    });
    sock.on('data', (chunk) => {
      buf += chunk;
      const nl = buf.indexOf('\n');
      if (nl !== -1) {
        const line = buf.slice(0, nl).trim();
        try {
          done(null, JSON.parse(line));
        } catch (e) {
          const err = new Error(`内核返回非法 JSON：${e.message}`);
          err.code = 'BAD_RESPONSE';
          err.phase = 'rpc';
          done(err);
        }
      }
    });
    sock.on('end', () => {
      if (settled) return;
      const line = buf.trim();
      if (!line) {
        const err = new Error('内核在返回响应前关闭了连接');
        err.code = 'ECONNRESET';
        err.phase = 'rpc';
        done(err);
        return;
      }
      try {
        done(null, JSON.parse(line));
      } catch (e) {
        const err = new Error(`内核返回非法 JSON：${e.message}`);
        err.code = 'BAD_RESPONSE';
        err.phase = 'rpc';
        done(err);
      }
    });
    sock.on('error', (err) => {
      err.phase = connected ? 'rpc' : 'connect';
      done(err);
    });
  });
}

export async function callCoreRpc(socketPath, method, params, { env = process.env, caller = null, timeoutMs = null } = {}) {
  const envTimeout = Number.parseInt(String(env.CHUB_RPC_TIMEOUT_MS || ''), 10);
  const resolvedTimeoutMs = Number.isFinite(envTimeout) && envTimeout > 0
    ? envTimeout
    : (Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : DEFAULT_RPC_TIMEOUT_MS);
  const retryDelays = resolveRetryDelays(env);
  const reqObj = {
    id: `req-${process.pid}-${Date.now()}`,
    v: 1,
    method,
    params: params ?? {},
    caller: caller ?? {
      pid: process.pid,
      cwd: process.cwd(),
      hcTermId: env.HC_TERMINAL_ID || null,
      subcliJob: env.CODINGHUB_SUBCLI_JOB || null,
    },
  };

  let lastErr = null;
  for (let attempt = 0; attempt <= retryDelays.length; attempt += 1) {
    try {
      return await singleUdsRpc(socketPath, reqObj, resolvedTimeoutMs);
    } catch (err) {
      lastErr = err;
      const retryable = err?.phase === 'connect' && (err.code === 'ENOENT' || err.code === 'ECONNREFUSED');
      if (!retryable || attempt >= retryDelays.length) break;
      await sleep(retryDelays[attempt]);
    }
  }
  throw lastErr;
}

function ensureTrailingNewline(text) {
  if (!text) return '';
  return text.endsWith('\n') ? text : `${text}\n`;
}

function formatScheduleTrigger(trigger) {
  if (!trigger || typeof trigger !== 'object') return '—';
  const pad2 = (n) => String(Number.isFinite(n) ? n : 0).padStart(2, '0');
  const kind = trigger.kind;
  if (kind === 'once_at') {
    return `once_at ${trigger.runAt || '—'}`;
  }
  if (kind === 'once_delay') {
    const mins = Number(trigger.delayMinutes);
    if (Number.isFinite(mins) && mins > 0) {
      const h = Math.floor(mins / 60);
      const m = mins % 60;
      const span = h > 0 ? (m > 0 ? `${h}h${m}m` : `${h}h`) : `${m}m`;
      return `once_delay ${span}`;
    }
    return 'once_delay —';
  }
  if (kind === 'daily') {
    return `daily ${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  if (kind === 'weekly') {
    const dayNames = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'];
    const days = Array.isArray(trigger.weekdays)
      ? trigger.weekdays.map((d) => dayNames[d] ?? String(d)).join(',')
      : '—';
    return `weekly ${days}@${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  if (kind === 'monthly') {
    return `monthly ${trigger.dayOfMonth ?? '—'}@${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  return String(kind || '—');
}

export function formatResultText(cmdKey, result) {
  if (cmdKey === 'mail read' || cmdKey === 'send' || cmdKey === 'read') {
    const out = typeof result?.output === 'string' ? result.output : '';
    return ensureTrailingNewline(out);
  }

  if (cmdKey === 'send --next-id') {
    return `${result?.coordId || ''}\n`;
  }

  if (cmdKey === 'status') {
    const h = result?.herdr || {};
    const methods = Array.isArray(result?.methods) ? result.methods.join(', ') : '';
    const lines = [
      `ok: ${Boolean(result?.ok)}`,
      `pid: ${result?.pid ?? '—'}`,
      `socket: ${result?.socketPath || '—'}`,
      `herdr: connected=${Boolean(h.connected)} seq=${h.seq ?? 0} terminals=${h.terminalCount ?? 0} reconnects=${h.reconnects ?? 0}`,
      `methods: ${methods || '—'}`,
    ];
    if (result?.version) lines.push(`version: ${result.version}`);
    if (result?.scriptsDir) lines.push(`scriptsDir: ${result.scriptsDir}`);
    if (result?.protocolVersion !== undefined && result?.protocolVersion !== null) {
      lines.push(`protocolVersion: ${result.protocolVersion}`);
    }
    if (Array.isArray(result?.capabilities)) {
      lines.push(`capabilities: ${result.capabilities.join(', ') || '—'}`);
    }
    if (result?.engines && typeof result.engines === 'object') {
      const engineNames = Object.keys(result.engines);
      lines.push(`engines: ${engineNames.length}${engineNames.length ? ` (${engineNames.join(', ')})` : ''}`);
    }
    lines.push('');
    return lines.join('\n');
  }

  if (cmdKey === 'resolve') {
    const c = result?.caller || {};
    return [
      `projectRoot: ${result?.projectRoot || '—'}`,
      `via: ${result?.via || '—'}`,
      `role: ${c.role || '—'}`,
      `name: ${c.name || '—'}`,
      `position: ${c.position || '—'}`,
      `hcTerm: ${c.hcTerm || '—'}`,
      `inHc: ${Boolean(c.inHc)}`,
      `unmapped: ${Boolean(c.unmapped)}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'who') {
    const lines = [];
    lines.push(`mode: ${result?.mode ?? 'M'}`);
    lines.push('名字\t职位\t引擎\thc终端\t原生会话id\t状态\t实时态');
    const live = result?.liveByTerm && typeof result.liveByTerm === 'object' ? result.liveByTerm : {};
    for (const m of Array.isArray(result?.members) ? result.members : []) {
      const name = m.name || m.role || '—';
      const position = m.position || m.role || '—';
      const term = m.hcTerm || '—';
      const liveInfo = m.hcTerm ? live[m.hcTerm] : null;
      const eff = liveInfo?.effectiveState || '—';
      lines.push(`${name}\t${position}\t${m.engine || '—'}\t${term}\t${m.nativeId || '—'}\t${m.status || '—'}\t${eff}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'hc ls') {
    const terms = Array.isArray(result?.terminals) ? result.terminals : [];
    if (terms.length === 0) return '(无终端)\n';
    const lines = ['地址\t名称\t状态\t实时态\tPID\t目录'];
    for (const t of terms) {
      lines.push(`${t.address || '—'}\t${t.name || '—'}\t${t.state || '—'}\t${t.effectiveState || '—'}\t${t.pid ?? '—'}\t${t.cwd || '—'}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'hc get') {
    const t = result?.terminal || {};
    return [
      `address: ${t.address || '—'}`,
      `name: ${t.name || '—'}`,
      `state: ${t.state || '—'}`,
      `effectiveState: ${t.effectiveState || '—'}`,
      `pid: ${t.pid ?? '—'}`,
      `fgPid: ${t.fgPid ?? '—'}`,
      `cwd: ${t.cwd || '—'}`,
      `status: ${t.status?.state || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule list') {
    const tasks = Array.isArray(result?.tasks) ? result.tasks : (Array.isArray(result) ? result : []);
    if (tasks.length === 0) return '(无计划任务)\n';
    const lines = ['ID\t状态\t名称\t收件人\t规则\t下次执行\t上次状态'];
    for (const t of tasks) {
      const id = t?.id || '—';
      const status = t?.enabled === false ? '停用' : '启用';
      const name = String(t?.name || '—').replace(/[\t\r\n]+/g, ' ');
      const to = t?.to || '—';
      const rule = formatScheduleTrigger(t?.trigger);
      const nextRunAt = t?.nextRunAt || '—';
      const lastStatus = t?.lastStatus || (t?.lastError ? `失败(${t.lastError})` : '—');
      lines.push(`${id}\t${status}\t${name}\t${to}\t${rule}\t${nextRunAt}\t${lastStatus}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'schedule add') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : (result || {});
    return [
      `id: ${t.id || '—'}`,
      `name: ${t.name || '—'}`,
      `to: ${t.to || '—'}`,
      `enabled: ${t.enabled === false ? 'false' : 'true'}`,
      `trigger: ${formatScheduleTrigger(t.trigger)}`,
      `nextRunAt: ${t.nextRunAt || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule enable' || cmdKey === 'schedule disable') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : (result || {});
    const enabled = typeof t.enabled === 'boolean' ? t.enabled : (cmdKey === 'schedule enable');
    return [
      `id: ${t.id || result?.id || '—'}`,
      `enabled: ${enabled}`,
      `nextRunAt: ${t.nextRunAt || result?.nextRunAt || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule run') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : {};
    const id = result?.id || t.id || '—';
    const ok = result?.ok !== undefined ? Boolean(result.ok) : !result?.error;
    const mailId = result?.mailId || result?.mail?.id || t.lastMailId || null;
    const errMsg = result?.error || t.lastError || null;
    const lines = [
      `ok: ${ok}`,
      `id: ${id}`,
    ];
    if (mailId) lines.push(`mailId: ${mailId}`);
    if (errMsg) lines.push(`error: ${errMsg}`);
    if (t.nextRunAt || result?.nextRunAt) lines.push(`nextRunAt: ${t.nextRunAt || result?.nextRunAt}`);
    lines.push('');
    return lines.join('\n');
  }

  if (cmdKey === 'schedule delete') {
    const id = result?.id || result?.deletedId || result?.task?.id || '—';
    const deleted = result?.deleted !== undefined ? Boolean(result.deleted) : true;
    return [
      `deleted: ${deleted}`,
      `id: ${id}`,
      '',
    ].join('\n');
  }

  return `${JSON.stringify(result, null, 2)}\n`;
}

function reportRpcFailure(resp) {
  const errObj = resp?.error || {};
  const errCode = typeof errObj.code === 'string' ? errObj.code : 'INTERNAL_ERROR';
  const exitCode = Number.isInteger(errObj.exitCode) ? errObj.exitCode : (ERROR_EXIT_MAP[errCode] ?? 1);
  let msg = errObj.message || `内核返回失败（${errCode}）`;
  if (errCode === 'SUBCLI_FORBIDDEN' && !msg.includes('subcli 任务内禁止调用')) {
    msg = `subcli 任务内禁止调用：${msg}`;
  }
  process.stderr.write(`codinghub: [${errCode}] ${msg}\n`);
  return exitCode;
}

function runLocalSubcliAttach(scriptsDir, projectRoot, attachArgs, env) {
  return new Promise((resolveExit) => {
    const scriptPath = join(scriptsDir, 'subcli.mjs');
    const childArgs = [scriptPath, 'attach', ...attachArgs, '--project-root', projectRoot];
    const child = spawn(process.execPath, childArgs, {
      stdio: 'inherit',
      env: { ...env, CODINGHUB_PROJECT_ROOT: projectRoot },
    });
    child.on('error', (err) => {
      process.stderr.write(`codinghub: 启动 subcli attach 失败：${err?.message || String(err)}\n`);
      resolveExit(1);
    });
    child.on('close', (code, signal) => {
      if (typeof code === 'number') resolveExit(code);
      else resolveExit(signal ? 1 : 0);
    });
  });
}

export async function runCli(argv = process.argv.slice(2), env = process.env) {
  const parsed = parseCliArgs(argv);
  if (parsed.kind === 'help') {
    process.stdout.write(parsed.text);
    return 0;
  }
  if (parsed.kind === 'version') {
    const version = readCliVersion();
    if (parsed.json) {
      process.stdout.write(`${JSON.stringify({ name: 'codinghub', version }, null, 2)}\n`);
    } else {
      process.stdout.write(`codinghub v${version}\n`);
    }
    return 0;
  }
  if (parsed.kind === 'error') {
    process.stderr.write(`codinghub: ${parsed.message}\n`);
    return parsed.exitCode;
  }

  if (parsed.kind === 'mcp_config') {
    const { renderMcpConfigSnippet } = await import('./mcp-server.mjs');
    let res;
    try {
      res = renderMcpConfigSnippet({
        engine: parsed.engine,
        command: parsed.command,
        role: parsed.role,
      });
    } catch (err) {
      process.stderr.write(`codinghub: ${err?.message || String(err)}\n`);
      return 2;
    }
    if (parsed.json) {
      process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
    } else {
      const body = ensureTrailingNewline(String(res?.content ?? ''));
      process.stdout.write(`# 目标配置路径：${res?.configPathHint || ''}\n${body}`);
    }
    return 0;
  }

  if (parsed.kind === 'mcp_serve') {
    const { runMcpStdioServer } = await import('./mcp-server.mjs');
    return await runMcpStdioServer({
      env,
      cwd: process.cwd(),
      roleOverride: parsed.role ?? null,
    });
  }

  if (parsed.kind === 'subcli_attach') {
    if (String(env.CODINGHUB_SUBCLI_JOB ?? '').trim()) {
      process.stderr.write('codinghub: [SUBCLI_FORBIDDEN] subcli 任务内禁止调用 subcli attach\n');
      return 2;
    }
    const sockPath = resolveCoreSocketPath(env);
    if (!sockPath) {
      process.stderr.write(
        'codinghub: 测试隔离态（CODINGHUB_TEST=1）禁止默认连向宿主机 socket；请显式设置 CODINGHUB_CORE_SOCK 指向临时测试 socket。\n'
      );
      return 3;
    }
    let healthResp;
    let resolveResp;
    try {
      healthResp = await callCoreRpc(sockPath, 'core.health', {}, { env });
      if (!healthResp || healthResp.ok !== true) return reportRpcFailure(healthResp);
      resolveResp = await callCoreRpc(sockPath, 'project.resolve', { projectRoot: parsed.projectRoot ?? null }, { env });
      if (!resolveResp || resolveResp.ok !== true) return reportRpcFailure(resolveResp);
    } catch (err) {
      const code = err?.code || 'ERR';
      process.stderr.write(
        `codinghub: 无法连接内核服务（${sockPath}，${code}）：${err?.message || String(err)}；请检查 codinghub.service 状态（systemctl --user status codinghub.service）。\n`
      );
      return 3;
    }
    const scriptsDir = String(healthResp.result?.scriptsDir ?? '').trim();
    const resolvedRoot = String(resolveResp.result?.projectRoot ?? '').trim();
    if (!scriptsDir) {
      process.stderr.write('codinghub: [CORE_UNAVAILABLE] 内核 core.health 未返回 scriptsDir，无法启动 subcli attach\n');
      return 3;
    }
    if (!resolvedRoot) {
      process.stderr.write('codinghub: [PROJECT_NOT_FOUND] 未解析出目标项目根目录\n');
      return 3;
    }
    return await runLocalSubcliAttach(scriptsDir, resolvedRoot, parsed.attachArgs, env);
  }

  const sockPath = resolveCoreSocketPath(env);
  if (!sockPath) {
    process.stderr.write(
      'codinghub: 测试隔离态（CODINGHUB_TEST=1）禁止默认连向宿主机 socket；请显式设置 CODINGHUB_CORE_SOCK 指向临时测试 socket。\n'
    );
    return 3;
  }

  let resp;
  try {
    resp = await callCoreRpc(sockPath, parsed.method, parsed.params, {
      env,
      timeoutMs: parsed.rpcTimeoutMs ?? null,
    });
  } catch (err) {
    const code = err?.code || 'ERR';
    process.stderr.write(
      `codinghub: 无法连接内核服务（${sockPath}，${code}）：${err?.message || String(err)}；请检查 codinghub.service 状态（systemctl --user status codinghub.service）。\n`
    );
    return 3;
  }

  if (!resp || resp.ok !== true) {
    return reportRpcFailure(resp);
  }

  if (parsed.method === 'ops.exec') {
    const out = typeof resp.result?.stdout === 'string' ? resp.result.stdout : '';
    const errOut = typeof resp.result?.stderr === 'string' ? resp.result.stderr : '';
    if (out) process.stdout.write(out);
    if (errOut) process.stderr.write(errOut);
    return Number.isInteger(resp.result?.exitCode) ? resp.result.exitCode : 0;
  }

  if (parsed.json) {
    process.stdout.write(`${JSON.stringify(resp.result, null, 2)}\n`);
  } else {
    process.stdout.write(formatResultText(parsed.cmdKey, resp.result));
  }
  return 0;
}

const IS_MAIN = (() => {
  if (!process.argv[1]) return false;
  const selfPath = fileURLToPath(import.meta.url);
  try {
    return realpathSync(process.argv[1]) === realpathSync(selfPath);
  } catch {
    return resolve(process.argv[1]) === selfPath;
  }
})();
if (IS_MAIN) {
  runCli(process.argv.slice(2), process.env)
    .then((code) => { process.exit(code); })
    .catch((err) => {
      process.stderr.write(`codinghub: 未捕获异常：${err?.message || String(err)}\n`);
      process.exit(1);
    });
}
