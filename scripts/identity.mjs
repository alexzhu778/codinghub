// 统一认人模块与 subcli 进程树拦截（阶段 083 · D3 & S2；阶段 085 S2 · D4 改造）
//
// 职责：
//   1. 检测当前进程是否处于 subcli 子任务环境内（环境变量 CODINGHUB_SUBCLI_JOB，或祖先 pid 命中
//      `tmux -L <socket> list-panes -s -t subcli` 的 pane_pid）；
//   2. assertNotInSubcli(scriptName)：在各 CLI 入口最顶部零副作用拦截（stderr 报错 + exit 2）；
//   3. resolveCallerRole(roster, opts)：统一调用者身份解析（HC_TERMINAL_ID 直配 → hc get → /proc 祖先链 → 宿主机）。

import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { basename, join } from 'node:path';
import {
  HC_BIN,
  collectAncestorPids,
  hc,
  hcRpc,
  isLockReadonly,
  parseHcTerminal,
  resolveFromProcAncestry,
} from './hc.mjs';

/** 默认 subcli tmux socket（085 S2 起与额度监控共用 codinghub socket）。 */
export const DEFAULT_SUBCLI_TMUX_SOCKET = 'codinghub';

/** subcli 统一 session 名（不再按项目 hash 生成 p-<hash>）。 */
export const SUBCLI_TMUX_SESSION = 'subcli';

/** 解析 subcli tmux socket 名称（未设或空白一律回退 DEFAULT_SUBCLI_TMUX_SOCKET）。 */
export function resolveSubcliTmuxSocket(env = process.env) {
  return String(env?.CODINGHUB_SUBCLI_TMUX_SOCKET ?? '').trim() || DEFAULT_SUBCLI_TMUX_SOCKET;
}

function resolveEffectiveProcRoot(procRoot, env) {
  return procRoot || String(env?.CODINGHUB_SUBCLI_PROC_ROOT ?? '').trim() || '/proc';
}

/** 清理 tmux 嵌套变量后执行 tmux list-panes，返回该 socket 上 subcli session 的 pane_pid 集合。 */
function listSubcliPanePids(socket, env) {
  const spawnEnv = { ...process.env, ...(env && typeof env === 'object' ? env : {}) };
  delete spawnEnv.TMUX;
  delete spawnEnv.TMUX_PANE;
  let res;
  try {
    res = spawnSync(
      'tmux',
      ['-L', socket, 'list-panes', '-s', '-t', SUBCLI_TMUX_SESSION, '-F', '#{pane_pid}'],
      { encoding: 'utf8', env: spawnEnv, timeout: 1000, maxBuffer: 1024 * 1024 },
    );
  } catch {
    return new Set();
  }
  if (!res || res.status !== 0 || !res.stdout) return new Set();
  const pids = new Set();
  for (const line of String(res.stdout).split(/\r?\n/)) {
    const pid = Number(line.trim());
    if (Number.isInteger(pid) && pid > 0) pids.add(pid);
  }
  return pids;
}

function cmdlineMatchesTmuxSocket(args, socket) {
  for (let i = 0; i < args.length; i += 1) {
    const a = args[i];
    if (a === '--') break;
    if (a === '-L') {
      if (i + 1 < args.length && args[i + 1] === socket) return true;
      i += 1;
      continue;
    }
    if (a.startsWith('-L') && a.length > 2) {
      if (a.slice(2) === socket) return true;
    }
  }
  return false;
}

/**
 * 检测是否处于 subcli 任务内：
 * ① env.CODINGHUB_SUBCLI_JOB 非空 ⇒ { inSubcli: true, job, via: 'env' }
 * ② 生产路径（effectiveProcRoot === '/proc'）：收集祖先 pid 集合，与 `tmux -L <socket> list-panes -s
 *    -t subcli` 返回的 pane_pid 集合求交 ⇒ { inSubcli: true, job: `tmux:${socket}`, via: 'proc_tmux' }；
 *    无交集直接 false——绝不回退 cmdline 扫描（避免把同 socket 下 quota 等非 subcli session 误判为 subcli）。
 * ③ 仅测试注入假 /proc（CODINGHUB_SUBCLI_PROC_ROOT / procRoot）：保留 083 S2 的 cmdline 扫描兼容。
 */
export function detectSubcliContext({
  env = process.env,
  procRoot,
  startPid = process.pid,
} = {}) {
  const envJob = String(env?.CODINGHUB_SUBCLI_JOB ?? '').trim();
  if (envJob) {
    return { inSubcli: true, job: envJob, via: 'env' };
  }

  const effectiveProcRoot = resolveEffectiveProcRoot(procRoot, env);
  const socket = resolveSubcliTmuxSocket(env);
  const ancestors = collectAncestorPids(startPid, effectiveProcRoot);

  // 仅测试注入假 /proc（CODINGHUB_SUBCLI_PROC_ROOT / procRoot）时生效，生产路径绝不走此分支。
  if (effectiveProcRoot !== '/proc') {
    for (const pid of ancestors) {
      let raw;
      try {
        raw = readFileSync(join(effectiveProcRoot, String(pid), 'cmdline'), 'utf8');
      } catch {
        continue;
      }
      if (!raw) continue;
      const tokens = raw.split('\0');
      while (tokens.length > 0 && tokens[tokens.length - 1] === '') tokens.pop();
      if (tokens.length === 0) continue;
      if (basename(tokens[0]) !== 'tmux') continue;
      if (cmdlineMatchesTmuxSocket(tokens.slice(1), socket)) {
        return { inSubcli: true, job: `tmux:${socket}`, via: 'proc_tmux' };
      }
    }
    return { inSubcli: false, job: null, via: null };
  }

  const panePids = listSubcliPanePids(socket, env);
  if (panePids.size > 0) {
    for (const pid of ancestors) {
      if (panePids.has(pid)) {
        return { inSubcli: true, job: `tmux:${socket}`, via: 'proc_tmux' };
      }
    }
  }

  return { inSubcli: false, job: null, via: null };
}

/**
 * 入口第一行守卫：若处于 subcli 任务内立即打印固定错误到 stderr 并 exit(2)（零副作用）。
 */
export function assertNotInSubcli(scriptName, opts = {}) {
  const ctx = detectSubcliContext(opts);
  if (ctx.inSubcli) {
    process.stderr.write(`subcli 任务内禁止调用 ${scriptName}（任务 ${ctx.job}）\n`);
    process.exit(2);
  }
  return ctx;
}

/**
 * 识别调用方身份（原 send.mjs::resolveFromRole 统一迁入并兼容 v3.5 name/position）：
 * 1) 优先按 $HC_TERMINAL_ID 直配 roster 成员；
 * 2) hc get / terminal.get 解析终端 name/address 并与 roster 匹配（未匹配标记 unmapped: true）；
 * 3) 沿 /proc/<pid>/stat 祖先链比对 hc ls 各终端 pid/fgPid；
 * 4) 仅当既无有效 $HC_TERMINAL_ID（或均未命中）又非任何 hc 终端子孙进程时，才判为宿主机 human（或 S 模式 agent）。
 */
export async function resolveCallerRole(roster, {
  env = process.env,
  procRoot,
  startPid = process.pid,
} = {}) {
  const effectiveProcRoot = resolveEffectiveProcRoot(procRoot, env);
  const members = Array.isArray(roster?.members) ? roster.members : [];
  const formatMemberHit = (hit, extra = {}) => ({
    role: hit.role,
    name: hit.name ?? hit.role,
    position: hit.position ?? hit.role,
    inHc: true,
    unmapped: false,
    resolutionError: null,
    ...extra,
  });
  const formatProcResult = (proc) => {
    if (!proc) return null;
    if (proc.unmapped) {
      return {
        role: proc.role,
        name: proc.name ?? proc.role,
        position: proc.position ?? null,
        hcTerm: proc.hcTerm ?? null,
        inHc: true,
        via: proc.via ?? 'proc',
        unmapped: true,
        resolutionError: null,
      };
    }
    const hit = members.find((m) => m.role === proc.role);
    return {
      role: proc.role,
      name: hit?.name ?? proc.name ?? proc.role,
      position: hit?.position ?? proc.position ?? proc.role,
      hcTerm: proc.hcTerm ?? hit?.hcTerm ?? null,
      inHc: true,
      via: proc.via ?? 'proc',
      unmapped: false,
      resolutionError: null,
    };
  };

  const selfTid = String(env?.HC_TERMINAL_ID ?? '').trim();
  if (selfTid) {
    const directHit = members.find(
      (m) => m.role !== 'human' && m.hcTerm && m.hcTerm !== '—' && m.hcTerm === selfTid
    );
    if (directHit) return formatMemberHit(directHit, { via: 'env_direct' });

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
      const hit = members.find(
        (m) => m.role !== 'human' && m.hcTerm && m.hcTerm !== '—' && (
          m.hcTerm === selfTid ||
          (Boolean(info.name) && m.hcTerm === info.name) ||
          (Boolean(info.address) && m.hcTerm === info.address)
        )
      );
      if (hit) return formatMemberHit(hit, { via: 'env_hc_get' });
      const unmappedRole = info.name || selfTid;
      return {
        role: unmappedRole,
        name: unmappedRole,
        position: null,
        inHc: true,
        via: 'env_unmapped',
        unmapped: true,
        resolutionError: null,
      };
    }
    const procFallback = await resolveFromProcAncestry(roster, { procRoot: effectiveProcRoot, startPid });
    if (procFallback) return formatProcResult(procFallback);
    return {
      role: null,
      name: null,
      position: null,
      inHc: true,
      via: null,
      unmapped: false,
      resolutionError: `无法解析当前 hc 终端 "${selfTid}" 的角色映射（hc get 失败且未在 roster 命中）——请核对 ledger/roster.md 与 hc ls`,
    };
  }

  const procHit = await resolveFromProcAncestry(roster, { procRoot: effectiveProcRoot, startPid });
  if (procHit) return formatProcResult(procHit);

  const hostRole = roster?.mode === 'S' ? 'agent' : 'human';
  return {
    role: hostRole,
    name: hostRole,
    position: hostRole,
    inHc: false,
    via: 'host',
    unmapped: false,
    resolutionError: null,
  };
}
