// L2 自动项目/席位归属解析库。
//
// 提供三项能力：
//   · collectAncestorPidsPure：沿 /proc/<pid>/stat 追溯祖先 pid，全程同步文件读取；
//   · detectSubcliContextAsync：异步探测当前调用是否位于 subcli 任务内；
//   · resolveProjectAndCaller：结合显式根、herdr 终端、注册表与 cwd 解析项目与调用方席位。
//
// 本模块只依赖 Node 内建模块与 scripts 下的 roster / registry / test-guard 三个基础库。

import { execFile } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { basename, join, resolve, sep } from 'node:path';
import { parseRoster } from '../../scripts/roster.mjs';
import { readRegistry } from '../../scripts/registry.mjs';
import { safeRealpath } from '../../scripts/test-guard.mjs';

const DEFAULT_PROC_ROOT = '/proc';
const DEFAULT_TMUX_SOCKET = 'codinghub';
const SUBCLI_TMUX_SESSION = 'subcli';
const MAX_ANCESTOR_HOPS = 64;
const TMUX_QUERY_TIMEOUT_MS = 1000;
const TMUX_QUERY_MAX_BUFFER = 1024 * 1024;

/** 只读解析 /proc/<pid>/environ 为键值对象；ENOENT/EACCES 等任意异常静默返回空对象。 */
export function readProcEnviron(procRoot, pid) {
  const num = toPid(pid);
  if (!num) return {};
  const root = toText(procRoot) || DEFAULT_PROC_ROOT;
  try {
    const raw = readFileSync(join(root, String(num), 'environ'), 'utf8');
    const out = {};
    for (const entry of raw.split('\0')) {
      if (!entry) continue;
      const eq = entry.indexOf('=');
      if (eq <= 0) continue;
      const key = entry.slice(0, eq);
      if (!Object.prototype.hasOwnProperty.call(out, key)) {
        out[key] = entry.slice(eq + 1);
      }
    }
    return out;
  } catch {
    return {};
  }
}

/** 只读核查 /proc/<pid> 目录是否存在（纯 fs，零外部命令）。 */
export function isProcPidAlive(pid, procRoot = DEFAULT_PROC_ROOT) {
  const num = toPid(pid);
  if (!num) return false;
  const root = toText(procRoot) || DEFAULT_PROC_ROOT;
  try {
    return existsSync(join(root, String(num)));
  } catch {
    return false;
  }
}

/** 沿 pid 祖先链读取 /proc/<p>/environ，命中 CODINGHUB_SUBCLI=1 或 CODINGHUB_SUBCLI_JOB 即强锁 subcli。 */
function detectSubcliFromProcEnviron(ancestors, procRoot) {
  if (!(ancestors instanceof Set) || ancestors.size === 0) return null;
  for (const pid of ancestors) {
    const procEnv = readProcEnviron(procRoot, pid);
    const job = toText(procEnv.CODINGHUB_SUBCLI_JOB);
    if (job) return { inSubcli: true, job, via: 'proc_environ' };
    if (toText(procEnv.CODINGHUB_SUBCLI) === '1') {
      return { inSubcli: true, job: `proc:${pid}`, via: 'proc_environ' };
    }
  }
  return null;
}

/** 统一文本规整：仅接受字符串/数字，去除首尾空白。 */
function toText(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' || typeof value === 'bigint') return String(value);
  return '';
}

/** 统一正整数 pid 规整。 */
function toPid(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 0 ? n : null;
}

/**
 * 纯 fs 收集 startPid 沿 /proc/<pid>/stat 向上追溯的全部祖先 pid（含自身）。
 * 不创建任何子进程；读取失败、pid 链断裂或发现环时立即停止。
 */
export function collectAncestorPidsPure(startPid, procRoot = DEFAULT_PROC_ROOT) {
  const pids = new Set();
  const root = toText(procRoot) || DEFAULT_PROC_ROOT;
  let current = toPid(startPid);
  for (let hop = 0; hop < MAX_ANCESTOR_HOPS && current; hop += 1) {
    if (pids.has(current)) break;
    pids.add(current);

    let stat;
    try {
      stat = readFileSync(join(root, String(current), 'stat'), 'utf8');
    } catch {
      break;
    }

    const closeParen = stat.lastIndexOf(')');
    if (closeParen < 0) break;
    // stat 格式：pid (comm) state ppid ...；comm 内可能含空格或右括号，故取最后一个 ')'。
    const fields = stat.slice(closeParen + 2).trim().split(/\s+/);
    const parent = Number(fields[1]);
    if (!Number.isInteger(parent) || parent <= 1 || parent === current) break;
    current = parent;
  }
  return pids;
}

/** 判断 tmux 参数是否显式指定了目标 socket。 */
function cmdlineMatchesSocket(args, socket) {
  for (let i = 0; i < args.length; i += 1) {
    const token = args[i];
    if (token === '--') break;
    if (token === '-L') {
      if (args[i + 1] === socket) return true;
      i += 1;
      continue;
    }
    if (token.startsWith('-L') && token.length > 2 && token.slice(2) === socket) {
      return true;
    }
  }
  return false;
}

/** 读取假 /proc 下的 cmdline token；文件缺失或为空时返回空数组。 */
function readCmdlineTokens(procRoot, pid) {
  let raw;
  try {
    raw = readFileSync(join(procRoot, String(pid), 'cmdline'), 'utf8');
  } catch {
    return [];
  }
  if (!raw) return [];
  const tokens = raw.split('\0');
  while (tokens.length > 0 && tokens[tokens.length - 1] === '') tokens.pop();
  return tokens;
}

/** tmux 子进程环境：合并调用方 env，并剔除会让 tmux 误认当前 pane 的嵌套变量。 */
function buildTmuxEnv(env) {
  const merged = { ...process.env, ...(env && typeof env === 'object' ? env : {}) };
  delete merged.TMUX;
  delete merged.TMUX_PANE;
  return merged;
}

/**
 * 执行一次异步文件命令（默认 node:child_process.execFile）。
 * 同时兼容回调式、Promise 式与同步返回字符串的测试注入实现；任何失败都收敛为空结果。
 */
function runFileQuery(file, args, options, execFileImpl) {
  const impl = typeof execFileImpl === 'function' ? execFileImpl : execFile;
  return new Promise((resolvePromise) => {
    let settled = false;
    let timer = null;

    const finish = (error, stdout) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      resolvePromise({
        error: error ?? null,
        stdout: stdout == null ? '' : String(stdout),
      });
    };

    const timeoutMs = Number(options?.timeout);
    if (Number.isFinite(timeoutMs) && timeoutMs > 0) {
      timer = setTimeout(() => finish(new Error('tmux query timeout'), ''), timeoutMs + 50);
    }

    let returned;
    try {
      returned = impl(file, args, options, (error, stdout) => finish(error, stdout));
    } catch (error) {
      finish(error, '');
      return;
    }

    if (returned && typeof returned.then === 'function') {
      returned
        .then((value) => {
          if (typeof value === 'string') {
            finish(null, value);
            return;
          }
          if (value && typeof value === 'object') {
            const status = Number(value.status);
            const failure = value.error
              ?? (Number.isInteger(status) && status > 0 ? new Error(`tmux exited ${status}`) : null);
            finish(failure, value.stdout ?? value.out ?? '');
          }
        })
        .catch((error) => finish(error, ''));
      return;
    }

    if (typeof returned === 'string') {
      finish(null, returned);
      return;
    }

    // 同步返回 { stdout } 的测试桩；真实 execFile 返回 ChildProcess（含 stream），不在此收敛。
    if (returned && typeof returned === 'object') {
      const stdoutValue = returned.stdout;
      if (typeof stdoutValue === 'string' || Buffer.isBuffer(stdoutValue)) {
        const status = Number(returned.status);
        const failure = returned.error
          ?? (Number.isInteger(status) && status > 0 ? new Error(`tmux exited ${status}`) : null);
        finish(failure, stdoutValue);
      }
    }
  });
}

/** 异步查询 subcli session 的 pane_pid 集合；超时或失败一律静默返回空集。 */
async function listSubcliPanePidsAsync(socket, env, execFileImpl) {
  const result = await runFileQuery(
    'tmux',
    ['-L', socket, 'list-panes', '-s', '-t', SUBCLI_TMUX_SESSION, '-F', '#{pane_pid}'],
    {
      encoding: 'utf8',
      timeout: TMUX_QUERY_TIMEOUT_MS,
      maxBuffer: TMUX_QUERY_MAX_BUFFER,
      env: buildTmuxEnv(env),
    },
    execFileImpl,
  );
  if (result.error) return new Set();

  const panePids = new Set();
  for (const line of result.stdout.split(/\r?\n/)) {
    const pid = toPid(line.trim());
    if (pid) panePids.add(pid);
  }
  return panePids;
}

/**
 * 异步检测 subcli 任务上下文：
 *   ① 环境变量或 caller.subcliJob 非空 ⇒ env；
 *   ② 测试假 /proc ⇒ 纯 fs 扫描祖先 cmdline 中的 tmux -L <socket> ⇒ proc；
 *   ③ 生产 /proc ⇒ 异步查询 tmux subcli pane_pid 并与祖先集求交 ⇒ tmux。
 */
export async function detectSubcliContextAsync({
  env = {},
  caller = null,
  callerPid = null,
  procRoot = null,
  socket = null,
  execFileImpl = null,
} = {}) {
  const safeEnv = env && typeof env === 'object' ? env : {};

  const envJob = toText(safeEnv.CODINGHUB_SUBCLI_JOB);
  if (envJob) return { inSubcli: true, job: envJob, via: 'env' };

  const callerJob = toText(caller?.subcliJob);
  if (callerJob) return { inSubcli: true, job: callerJob, via: 'env' };

  const effectiveProcRoot = toText(procRoot)
    || toText(safeEnv.CODINGHUB_SUBCLI_PROC_ROOT)
    || DEFAULT_PROC_ROOT;
  const tmuxSocket = toText(socket)
    || toText(safeEnv.CODINGHUB_SUBCLI_TMUX_SOCKET)
    || toText(safeEnv.CODINGHUB_TMUX_SOCKET)
    || DEFAULT_TMUX_SOCKET;
  const startPid = toPid(callerPid) ?? toPid(caller?.pid) ?? process.pid;
  const ancestors = collectAncestorPidsPure(startPid, effectiveProcRoot);

  // 095-120 P0-2：读取 /proc/<p>/environ 祖先链防伪，无视客户端自报字段强制锁定 subcli
  const fromProcEnv = detectSubcliFromProcEnviron(ancestors, effectiveProcRoot);
  if (fromProcEnv) return fromProcEnv;

  if (effectiveProcRoot !== DEFAULT_PROC_ROOT) {
    for (const pid of ancestors) {
      const tokens = readCmdlineTokens(effectiveProcRoot, pid);
      if (tokens.length === 0) continue;
      if (basename(tokens[0]) !== 'tmux') continue;
      if (cmdlineMatchesSocket(tokens.slice(1), tmuxSocket)) {
        return { inSubcli: true, job: `tmux:${tmuxSocket}`, via: 'proc' };
      }
    }
    return { inSubcli: false, job: null, via: null };
  }

  const panePids = await listSubcliPanePidsAsync(tmuxSocket, safeEnv, execFileImpl);
  if (panePids.size > 0) {
    for (const pid of ancestors) {
      if (panePids.has(pid)) {
        return { inSubcli: true, job: `tmux:${tmuxSocket}`, via: 'tmux' };
      }
    }
  }
  return { inSubcli: false, job: null, via: null };
}

/** 终端列表规整：兼容 fgPid 与 foreground.pid 两种前台 pid 表示。 */
function normalizeTerminals(terminals) {
  if (!Array.isArray(terminals)) return [];
  const out = [];
  for (const item of terminals) {
    if (!item || typeof item !== 'object') continue;
    out.push({
      address: toText(item.address),
      name: toText(item.name),
      id: toText(item.id),
      state: toText(item.state).toLowerCase(),
      pid: toPid(item.pid),
      fgPid: toPid(item.fgPid ?? item.foreground?.pid),
    });
  }
  return out;
}

/** 终端的全部可用标识（address / name / id）。 */
function terminalNames(terminal) {
  const names = new Set();
  for (const value of [terminal?.id, terminal?.address, terminal?.name]) {
    const text = toText(value);
    if (text && text !== '—') names.add(text);
  }
  return names;
}

/** 在 roster 的非 human 成员中按 hcTerm 命中第一个成员。 */
function findMemberByNames(roster, names) {
  const members = Array.isArray(roster?.members) ? roster.members : [];
  if (members.length === 0 || !(names instanceof Set) || names.size === 0) return null;

  const wanted = new Set();
  for (const value of names) {
    const text = toText(value);
    if (text && text !== '—') wanted.add(text);
  }
  if (wanted.size === 0) return null;

  return members.find((member) => {
    if (!member || member.role === 'human') return false;
    const term = toText(member.hcTerm);
    return Boolean(term) && term !== '—' && wanted.has(term);
  }) ?? null;
}

/** 成员命中后的统一 caller 形状。 */
function memberCaller(member) {
  const role = toText(member?.role) || toText(member?.name);
  return {
    role: role || null,
    name: toText(member?.name) || role || null,
    position: toText(member?.position) || role || null,
    hcTerm: toText(member?.hcTerm) || null,
    inHc: true,
    unmapped: false,
  };
}

/** herdr 终端存在但未归属当前项目时的统一 caller 形状。 */
function unmappedCaller(terminal) {
  return {
    role: null,
    name: null,
    position: null,
    hcTerm: toText(terminal?.name) || toText(terminal?.address) || toText(terminal?.id) || null,
    inHc: true,
    unmapped: true,
  };
}

/** 无终端宿主机调用方的统一 caller 形状。 */
function hostCaller() {
  return {
    role: 'human',
    name: 'human',
    position: 'human',
    hcTerm: null,
    inHc: false,
    unmapped: false,
  };
}

/** PROJECT_NOT_FOUND 统一返回。 */
function projectNotFound(message) {
  return { error: 'PROJECT_NOT_FOUND', message: String(message ?? '') };
}

/** 读取注册表候选项目（优先显式列表；未传时读 registry）。 */
function loadRegistryProjects(env) {
  const registryPath = toText(env?.CODINGHUB_PROJECTS_FILE)
    || toText(env?.MULTI_CLI_PROJECTS_FILE);
  try {
    return registryPath ? readRegistry(registryPath).projects : readRegistry().projects;
  } catch {
    return [];
  }
}

/** 构建候选项目列表：目录 safeRealpath 归一化并去重。 */
function buildCandidates(registryProjects, env) {
  const source = Array.isArray(registryProjects)
    ? registryProjects
    : Array.isArray(registryProjects?.projects)
      ? registryProjects.projects
      : loadRegistryProjects(env);

  const candidates = [];
  const seen = new Set();
  for (const entry of source) {
    if (!entry) continue;
    const rawDir = typeof entry === 'string' ? toText(entry) : toText(entry?.dir);
    if (!rawDir) continue;
    const dir = safeRealpath(resolve(rawDir));
    if (seen.has(dir)) continue;
    seen.add(dir);
    candidates.push({
      dir,
      name: entry && typeof entry === 'object' ? toText(entry.name) : '',
      mode: entry && typeof entry === 'object' ? toText(entry.mode) : '',
      roster: null,
      rosterLoaded: false,
    });
  }

  // 单项目 roster 缺失或解析失败时安全跳过，绝不把坏项目当作可归属项目。
  return candidates.filter((candidate) => loadCandidateRoster(candidate) !== null);
}

/** 读取候选项目的 ledger/roster.md；缺文件或解析失败安全返回 null。 */
function loadCandidateRoster(candidate) {
  if (!candidate) return null;
  if (candidate.rosterLoaded) return candidate.roster;
  candidate.rosterLoaded = true;
  const rosterPath = join(candidate.dir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return null;
  try {
    const parsed = parseRoster(candidate.dir, { defaultMode: 'M' });
    // 零成员 roster 视作坏文件安全跳过；仅人工成员（human）的 roster 仍可用。
    candidate.roster = Array.isArray(parsed?.members) && parsed.members.length > 0 ? parsed : null;
  } catch {
    candidate.roster = null;
  }
  return candidate.roster;
}

/** 读取指定项目根的 roster；缺文件或解析失败安全返回 null。 */
function loadRosterAt(root) {
  const rosterPath = join(root, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return null;
  try {
    return parseRoster(root, { defaultMode: 'M' });
  } catch {
    return null;
  }
}

/** 按 terminal 标识查找终端。 */
function findTerminalById(terminals, id) {
  const wanted = toText(id);
  if (!wanted) return null;
  return terminals.find((terminal) => (
    terminal.address === wanted
    || terminal.name === wanted
    || terminal.id === wanted
  )) ?? null;
}

/** 按祖先 pid 集合查找活跃终端（兼容 state 省略的测试数据）。 */
function findTerminalByAncestors(terminals, ancestors) {
  if (!(ancestors instanceof Set) || ancestors.size === 0) return null;
  for (const terminal of terminals) {
    if (terminal.state && terminal.state !== 'live') continue;
    if (terminal.pid && ancestors.has(terminal.pid)) return terminal;
    if (terminal.fgPid && ancestors.has(terminal.fgPid)) return terminal;
  }
  return null;
}

/** cwd 规整为 safeRealpath 后的绝对路径。 */
function normalizeCwd(cwd) {
  const text = toText(cwd);
  if (!text) return null;
  return safeRealpath(resolve(text));
}

/** 目录边界安全的前缀判断，防止 /tmp/proj 误命中 /tmp/proj2。 */
function isPathInside(cwd, dir) {
  if (!cwd || !dir) return false;
  if (cwd === dir) return true;
  const prefix = dir.endsWith(sep) ? dir : `${dir}${sep}`;
  return cwd.startsWith(prefix);
}

/** 在候选项目中按 cwd 最长目录前缀选择唯一项目。 */
function bestCwdCandidate(candidates, cwd) {
  const normalized = normalizeCwd(cwd);
  if (!normalized) return null;
  let best = null;
  for (const candidate of candidates) {
    if (!candidate?.dir || !isPathInside(normalized, candidate.dir)) continue;
    if (!best || candidate.dir.length > best.dir.length) best = candidate;
  }
  return best;
}

/**
 * 在全部候选中按一组终端标识匹配成员；
 * 多项目重名冲突时结合调用方 cwd 做最长前缀消歧，仍不唯一则视为未命中。
 */
function resolveCandidateMatches(candidates, names, cwd) {
  const matches = [];
  for (const candidate of candidates) {
    const roster = loadCandidateRoster(candidate);
    const member = findMemberByNames(roster, names);
    if (member) matches.push({ candidate, roster, member });
  }

  if (matches.length === 1) return matches[0];
  if (matches.length > 1) {
    const preferred = bestCwdCandidate(matches.map((match) => match.candidate), cwd);
    if (!preferred) return null;
    return matches.find((match) => match.candidate === preferred) ?? null;
  }
  return null;
}

/**
 * 优先级 1：显式项目根。
 * 路径必须可解析出 ledger/roster.md；在其中依次按 $HC_TERMINAL_ID、terminals 解析、
 * /proc 祖先链匹配成员，全部未命中时按是否位于 herdr 终端返回 unmapped 或宿主机 human。
 */
function resolveExplicitProject(explicitProjectRoot, context) {
  const { caller, terminals, env, procRoot } = context;
  const rawRoot = toText(explicitProjectRoot);
  if (!rawRoot) return null;

  const projectRoot = safeRealpath(resolve(rawRoot));
  const roster = loadRosterAt(projectRoot);
  if (!roster) {
    return projectNotFound(`显式项目根不存在或缺少可解析的 ledger/roster.md：${rawRoot}`);
  }

  const ids = [];
  const envTermId = toText(env?.HC_TERMINAL_ID);
  if (envTermId) ids.push(envTermId);
  const callerTermId = toText(caller?.hcTermId);
  if (callerTermId && !ids.includes(callerTermId)) ids.push(callerTermId);

  let detectedTerminal = null;

  for (const id of ids) {
    const direct = findMemberByNames(roster, new Set([id]));
    if (direct) {
      return { projectRoot, via: 'explicit', roster, caller: memberCaller(direct) };
    }

    const terminal = findTerminalById(terminals, id);
    if (terminal) {
      if (!detectedTerminal) detectedTerminal = terminal;
      const hit = findMemberByNames(roster, terminalNames(terminal));
      if (hit) {
        return { projectRoot, via: 'explicit', roster, caller: memberCaller(hit) };
      }
    }
  }

  const callerPid = toPid(caller?.pid);
  if (callerPid) {
    const ancestors = collectAncestorPidsPure(callerPid, procRoot);
    const terminal = findTerminalByAncestors(terminals, ancestors);
    if (terminal) {
      if (!detectedTerminal) detectedTerminal = terminal;
      const hit = findMemberByNames(roster, terminalNames(terminal));
      if (hit) {
        return { projectRoot, via: 'explicit', roster, caller: memberCaller(hit) };
      }
    }
  }

  const unmappedTerm = detectedTerminal || (ids.length > 0 ? { address: ids[0] } : null);
  if (unmappedTerm) {
    return { projectRoot, via: 'explicit', roster, caller: unmappedCaller(unmappedTerm) };
  }
  if (context.terminalsUnavailable === true) {
    return {
      error: 'CORE_UNAVAILABLE',
      message: 'herdr-core 终端列表不可用，拒绝回落为宿主机 human 身份',
    };
  }
  return { projectRoot, via: 'explicit', roster, caller: hostCaller() };
}

/**
 * 优先级 2：终端归属精准反查。
 * 先按 caller.hcTermId / $HC_TERMINAL_ID 定位终端，再用 caller.pid 的 /proc 祖先链命中活跃终端；
 * 在全部注册表项目中匹配成员 hcTerm。终端存在但无项目归属且 cwd 命中时返回 unmapped。
 */
function resolveByTerminal(candidates, context) {
  const { caller, terminals, env, procRoot, cwd } = context;
  const termId = toText(caller?.hcTermId) || toText(env?.HC_TERMINAL_ID);
  let detectedTerminal = null;

  if (termId) {
    const terminal = findTerminalById(terminals, termId);
    if (terminal) detectedTerminal = terminal;

    const names = terminal ? terminalNames(terminal) : new Set();
    names.add(termId);
    const match = resolveCandidateMatches(candidates, names, cwd);
    if (match) {
      return {
        projectRoot: match.candidate.dir,
        via: 'hc_term',
        roster: match.roster,
        caller: memberCaller(match.member),
      };
    }
  }

  const callerPid = toPid(caller?.pid);
  if (callerPid) {
    const ancestors = collectAncestorPidsPure(callerPid, procRoot);
    const terminal = findTerminalByAncestors(terminals, ancestors);
    if (terminal) {
      if (!detectedTerminal) detectedTerminal = terminal;
      const match = resolveCandidateMatches(candidates, terminalNames(terminal), cwd);
      if (match) {
        return {
          projectRoot: match.candidate.dir,
          via: 'proc',
          roster: match.roster,
          caller: memberCaller(match.member),
        };
      }
    }
  }

  const unmappedTerm = detectedTerminal || (termId ? { address: termId } : null);
  if (unmappedTerm) {
    const cwdCandidate = bestCwdCandidate(candidates, cwd);
    if (cwdCandidate) {
      return {
        projectRoot: cwdCandidate.dir,
        via: 'cwd',
        roster: loadCandidateRoster(cwdCandidate),
        caller: unmappedCaller(unmappedTerm),
      };
    }
  }
  return null;
}

/**
 * 解析调用方所属项目与席位。
 *
 * 优先级：显式项目根 > 终端归属精准反查 > cwd 最长目录前缀兜底。
 * 统一返回 { projectRoot, via, roster, caller }；全部未命中返回 PROJECT_NOT_FOUND。
 */
export function resolveProjectAndCaller({
  caller = {},
  explicitProjectRoot = null,
  terminals = [],
  terminalsUnavailable = false,
  registryProjects = null,
  procRoot = null,
  env = process.env,
} = {}) {
  const safeCaller = caller && typeof caller === 'object' ? caller : {};
  const safeEnv = env && typeof env === 'object' ? env : {};
  const effectiveProcRoot = toText(procRoot)
    || toText(safeEnv.CODINGHUB_SUBCLI_PROC_ROOT)
    || DEFAULT_PROC_ROOT;
  const callerPid = toPid(safeCaller.pid);
  const procEnv = callerPid ? readProcEnviron(effectiveProcRoot, callerPid) : {};
  const procHcTermId = toText(procEnv.HC_TERMINAL_ID);
  const effectiveCaller = (!toText(safeCaller.hcTermId) && procHcTermId)
    ? { ...safeCaller, hcTermId: procHcTermId }
    : safeCaller;
  const context = {
    caller: effectiveCaller,
    terminals: normalizeTerminals(terminals),
    terminalsUnavailable: Boolean(terminalsUnavailable),
    procSeatHint: Boolean(procHcTermId || toText(procEnv.CODINGHUB_SEAT)),
    env: safeEnv,
    procRoot: effectiveProcRoot,
    cwd: effectiveCaller.cwd,
  };

  if (toText(explicitProjectRoot)) {
    return resolveExplicitProject(explicitProjectRoot, context);
  }

  const candidates = buildCandidates(registryProjects, safeEnv);

  const terminalResult = resolveByTerminal(candidates, context);
  if (terminalResult) return terminalResult;

  if (context.terminalsUnavailable === true) {
    return {
      error: 'CORE_UNAVAILABLE',
      message: 'herdr-core 终端列表不可用，拒绝回落为宿主机 human 身份',
    };
  }

  const cwdCandidate = bestCwdCandidate(candidates, effectiveCaller.cwd);
  if (cwdCandidate) {
    return {
      projectRoot: cwdCandidate.dir,
      via: 'cwd',
      roster: loadCandidateRoster(cwdCandidate),
      caller: hostCaller(),
    };
  }

  return projectNotFound('未能在注册表项目中定位调用方归属（终端与 cwd 均未命中）');
}
