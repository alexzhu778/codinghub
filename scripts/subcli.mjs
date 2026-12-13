#!/usr/bin/env node
// Stage 083 S5 (D9): subcli.mjs CLI 主入口
//
// 用法：
//   node scripts/subcli.mjs spawn  --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>] [--project-root <dir>]
//   node scripts/subcli.mjs run    --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>] [--wait <秒>] [--project-root <dir>]
//   node scripts/subcli.mjs resume <job> (--message <text> | --message-file <f>) [--project-root <dir>]
//   node scripts/subcli.mjs status [<job>] [--all] [--json] [--project-root <dir>]
//   node scripts/subcli.mjs cancel <job> [--project-root <dir>]
//   node scripts/subcli.mjs merge  <job> [--message <m>] [--force] [--project-root <dir>]
//   node scripts/subcli.mjs discard <job> [--project-root <dir>]
//   node scripts/subcli.mjs gc     [--days 7] [--force] [--project-root <dir>]
//   node scripts/subcli.mjs attach <job> [--project-root <dir>]
//   node scripts/subcli.mjs reap   [--project-root <dir>]
//   node scripts/subcli.mjs _pane  <job> [--project-root <dir>]
//   node scripts/subcli.mjs kickoff --stage <NNN> --to <名字> [--id C###] [--project-root <dir>]
//   node scripts/subcli.mjs adopt  <job> --to <名字> [--project-root <dir>]
//   node scripts/subcli.mjs worktree --title <标题> [--repo <相对路径>] [--allow-dirty-base] [--project-root <dir>]

import { appendFileSync, chmodSync, existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { getSubcliSpec, isPidAlive, canSpawnSubcli } from './engines.mjs';
import { assertNotInSubcli, resolveCallerRole, resolveSubcliTmuxSocket } from './identity.mjs';
import { findProjectRoot, parseRoster, validateSubcliRows } from './roster.mjs';
import { assertWritableRoot } from './test-guard.mjs';
import { formatCardMarkdown } from './subcli/card.mjs';
import {
  SUBCLI_TMUX_SESSION,
  generateJobId,
  initJobDirectory,
  isNativeCopyJob,
  isValidJobId,
  jobDirFor,
  jobPaths,
  listAllJobMetas,
  readJobMeta,
  readWaitLock,
  removeWaitLock,
  resolveJobTmuxMeta,
  tmuxPaneInfoForMeta,
  tmuxWindowName,
  updateJobMetaLocked,
  withJobLock,
  writeJobMeta,
  writeWaitLock,
} from './subcli/jobs.mjs';
import { getBackend, resolveSubcliBackend } from './subcli/backends/index.mjs';
import { resolveSubcliPolicy } from './subcli/policy.mjs';
import { killProcessGroup, reapSubcliJobs, runJobPane } from './subcli/runner.mjs';
import { loadTaskFile } from './subcli/taskfile.mjs';
import { allocateFreePort, cargoTargetDirFor, commitWorktree, createWorktree, discardJob, gcWorktrees, mergeJob, rollbackJob, worktreeHasPendingChanges } from './subcli/worktree.mjs';

const SELF_PATH = fileURLToPath(import.meta.url);
const DEFAULT_WAIT_SECONDS = 600;
const SLEEP_CELL = new Int32Array(new SharedArrayBuffer(4));
const RUST_SPECIAL_FILENAMES = new Set(['Cargo.toml', 'Cargo.lock', 'build.rs']);

/** 判断单个路径条目是否为 Rust 文件（按文件类型，不按目录；结尾 / 视为目录）。 */
export function isRustFilePath(rawPath) {
  const s = String(rawPath ?? '').trim().replace(/\\/g, '/').replace(/^\.\//, '');
  if (!s || s.endsWith('/')) return false;
  const base = basename(s);
  return base.endsWith('.rs') || RUST_SPECIAL_FILENAMES.has(base);
}

/** 判定任务单是否为 Rust 任务：files 命中 Rust 文件 / verify 含 cargo 或 test:panel / 头部显式 rust: true。 */
export function detectRustTask(task) {
  const t = task && typeof task === 'object' ? task : {};
  const files = Array.isArray(t.files) ? t.files : [];
  for (const file of files) {
    if (isRustFilePath(file)) {
      return { rust: true, rustReason: `files:${String(file).trim()}` };
    }
  }
  const verify = Array.isArray(t.verify) ? t.verify : [];
  for (const rawCmd of verify) {
    const cmd = String(rawCmd ?? '');
    if (/\bcargo\b/i.test(cmd)) {
      return { rust: true, rustReason: `verify:cargo:${cmd.trim()}` };
    }
    if (cmd.includes('test:panel')) {
      return { rust: true, rustReason: `verify:test:panel:${cmd.trim()}` };
    }
  }
  if (t.rust === true) {
    return { rust: true, rustReason: 'header:rust' };
  }
  return { rust: false, rustReason: null };
}

/** 任务元信息是否属于 Rust（历史无 rust 字段时按 files/verify 回退判定）。 */
function isRustJobMeta(meta) {
  if (!meta || typeof meta !== 'object') return false;
  if (typeof meta.rust === 'boolean') return meta.rust;
  return detectRustTask({ files: meta.files, verify: meta.verify }).rust;
}

function describeOpenWriteJobs(jobs) {
  return jobs.map((m) => `${m.job} (${m.status || 'unknown'})`).join(', ');
}

// ---------- Stage 134 S1a（T559）：双终端后端按 meta 分发（老任务无 backend 按 tmux 兼容） ----------

/** meta 的有效后端名：`meta.backend` 非空则其小写值，否则 'tmux'（老任务兼容）。 */
function backendNameOfMeta(meta) {
  return meta && typeof meta.backend === 'string' && meta.backend.trim()
    ? meta.backend.trim().toLowerCase()
    : 'tmux';
}

/** 按 meta 取后端；meta.backend 非法时回退 tmux（绝不因脏 meta 让 status/cancel 崩溃）。 */
function backendForMeta(meta) {
  const name = backendNameOfMeta(meta);
  try {
    return { name, backend: getBackend(name) };
  } catch {
    return { name: 'tmux', backend: getBackend('tmux') };
  }
}

function validHerdrParentTerm(parentTerm) {
  const s = typeof parentTerm === 'string' ? parentTerm.trim() : '';
  return s && s !== '—' && s !== '-' ? s : null;
}

/** 按 meta 后端判活（副本任务无终端恒 false）；herdr 任务走 herdr 后端、tmux 任务走 tmux 后端。 */
function isBackendJobAlive(projectRoot, meta) {
  if (!meta || typeof meta !== 'object' || isNativeCopyJob(meta)) return false;
  const { backend } = backendForMeta(meta);
  return backend.alive({ ...backend.locate(meta), projectRoot });
}

function isDirectInvocation() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(process.argv[1]) === realpathSync(SELF_PATH);
  } catch {
    return resolve(process.argv[1]) === SELF_PATH;
  }
}

function sleepSyncMs(ms) {
  if (ms > 0) Atomics.wait(SLEEP_CELL, 0, 0, ms);
}

function fail(code, msg) {
  process.stderr.write(`${msg}\n`);
  process.exit(code);
}

function extractSubcommand(rawArgs) {
  const valueFlags = new Set([
    '--task', '--subcli', '--role', '--parent', '--wait',
    '--message', '--message-file', '--days', '--project-root',
    '--stage', '--to', '--id', '--title',
  ]);
  for (let i = 0; i < rawArgs.length; i += 1) {
    const a = rawArgs[i];
    if (valueFlags.has(a)) {
      i += 1;
      continue;
    }
    if (a.startsWith('-')) continue;
    return a;
  }
  return '';
}

const RAW_ARGS = process.argv.slice(2);
const SUBCMD = extractSubcommand(RAW_ARGS);

// 入口第一行守卫：在 subcli 任务内仅允许 _pane，其余全部子命令（含 spawn）一律拦截退出 2。
// 被测试/其他模块 import 时只导出纯函数，不执行 CLI 副作用。
const IS_MAIN = isDirectInvocation();
if (IS_MAIN && SUBCMD !== '_pane') {
  assertNotInSubcli('subcli.mjs');
}

function parseCliArgs(rawArgs) {
  const valueFlags = new Map([
    ['--task', 'task'],
    ['--subcli', 'subcli'],
    ['--role', 'role'],
    ['--parent', 'parent'],
    ['--wait', 'wait'],
    ['--message', 'message'],
    ['--message-file', 'messageFile'],
    ['--days', 'days'],
    ['--project-root', 'projectRoot'],
    ['--stage', 'stage'],
    ['--to', 'to'],
    ['--id', 'id'],
    ['--title', 'title'],
  ]);
  const boolFlags = new Map([
    ['--allow-dirty-base', 'allowDirtyBase'],
    ['--all', 'all'],
    ['--json', 'json'],
    ['--force', 'force'],
    ['--dry-run', 'dryRun'],
    ['--help', 'help'],
    ['-h', 'help'],
  ]);

  const opts = {};
  const positional = [];
  for (let i = 0; i < rawArgs.length; i += 1) {
    const a = rawArgs[i];
    if (boolFlags.has(a)) {
      opts[boolFlags.get(a)] = true;
      continue;
    }
    if (valueFlags.has(a)) {
      if (i + 1 >= rawArgs.length) {
        fail(2, `${a} 缺少参数值`);
      }
      const val = rawArgs[++i];
      if (a !== '--message' && val.startsWith('-')) {
        fail(2, `${a} 参数值不能以 '-' 开头: ${val}`);
      }
      opts[valueFlags.get(a)] = val;
      continue;
    }
    if (a.startsWith('-')) {
      fail(2, `未知选项 "${a}"`);
    }
    positional.push(a);
  }
  return { opts, positional };
}

function resolveProjectRootOrFail(explicitRoot) {
  const root = findProjectRoot(explicitRoot);
  if (!root) {
    fail(3, '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  }
  return root;
}

function loadRosterOrFail(root) {
  try {
    return parseRoster(root);
  } catch (err) {
    fail(3, `读取 ledger/roster.md 失败: ${err?.message || err}`);
  }
}

function isHostHuman(detected, roster) {
  return Boolean(!detected.inHc && detected.role === 'human' && roster?.mode !== 'S');
}

async function resolveCallerOrFail(roster) {
  const detected = await resolveCallerRole(roster);
  if (detected.resolutionError) {
    fail(3, detected.resolutionError);
  }
  if (detected.unmapped) {
    fail(2, `当前终端未映射至 roster 成员（${detected.role}），无权操作 subcli`);
  }
  return detected;
}

// ---------------- 开工前审读闸门（阶段 087 S9 / D5） ----------------

const STAGE_DIR_RE = /^(\d{3})-/;

/** 列出 work/stages/ 下所有 `NNN-` 阶段目录，按编号升序返回 [{ num, dirName }]。 */
export function listStageDirs(projectRoot) {
  const stagesDir = join(projectRoot, 'work', 'stages');
  if (!existsSync(stagesDir)) return [];
  const out = [];
  for (const ent of readdirSync(stagesDir, { withFileTypes: true })) {
    if (!ent.isDirectory()) continue;
    const m = STAGE_DIR_RE.exec(ent.name);
    if (!m) continue;
    out.push({ num: Number(m[1]), dirName: ent.name });
  }
  out.sort((a, b) => (a.num - b.num) || a.dirName.localeCompare(b.dirName));
  return out;
}

/** 当前活跃阶段目录名（编号最大的 `NNN-` 目录）；项目尚无阶段目录时返回 null。 */
export function activeStageDirName(projectRoot) {
  const dirs = listStageDirs(projectRoot);
  return dirs.length > 0 ? dirs[dirs.length - 1].dirName : null;
}

export function kickoffRecordPath(projectRoot) {
  return join(projectRoot, 'work', 'runtime', 'subcli-kickoff.json');
}

/** 读开工记录；文件不存在或损坏一律返回 null（视同「未登记开工」）。 */
export function readKickoffRecord(projectRoot) {
  const target = kickoffRecordPath(projectRoot);
  if (!existsSync(target)) return null;
  try {
    const parsed = JSON.parse(readFileSync(target, 'utf8'));
    if (!parsed || typeof parsed !== 'object') return null;
    const stage = typeof parsed.stage === 'string' ? parsed.stage : '';
    if (!stage) return null;
    const members = parsed.members && typeof parsed.members === 'object' ? parsed.members : {};
    return { stage, members };
  } catch {
    return null;
  }
}

/** 原子写开工记录：先写同目录临时文件（0600）再 rename，rename 后补一次 chmod 抵消 umask。 */
function writeKickoffRecord(projectRoot, record) {
  assertWritableRoot(projectRoot, 'subcli.kickoff');
  const target = kickoffRecordPath(projectRoot);
  const dir = dirname(target);
  mkdirSync(dir, { recursive: true });
  const tmp = join(dir, `.subcli-kickoff.json.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`);
  writeFileSync(tmp, `${JSON.stringify(record, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
  try { chmodSync(tmp, 0o600); } catch { /* umask 已足够时忽略 */ }
  try {
    renameSync(tmp, target);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
  try { chmodSync(target, 0o600); } catch { /* ignore */ }
}

/**
 * D5 写任务闸门（纯判定，便于测试）：
 * 仅当 M 模式 + 调用者职位为 supervisor（非宿主机 human）+ 存在 `NNN-` 阶段目录 + role 为 write 时生效，
 * 要求开工记录 stage 等于当前活跃阶段且 members 含调用者名字。
 * 返回 { ok, required, stage, callerName, message }。
 */
export function checkKickoffGate({ projectRoot, roster, detected, role }) {
  const skip = { ok: true, required: false, stage: null };
  if (role !== 'write') return skip;
  if (roster?.mode !== 'M') return skip;
  if (isHostHuman(detected, roster)) return skip;
  if (detected?.position !== 'supervisor') return skip;
  const activeStage = activeStageDirName(projectRoot);
  if (!activeStage) return skip;

  const callerName = detected.name || detected.role;
  const record = readKickoffRecord(projectRoot);
  const registered = Boolean(record)
    && record.stage === activeStage
    && Object.prototype.hasOwnProperty.call(record.members, callerName);
  if (registered) return { ok: true, required: true, stage: activeStage };
  return {
    ok: false,
    required: true,
    stage: activeStage,
    callerName,
    message: `未获 leader『开工』答复（阶段 ${activeStage}）：先写开工前审读请示报 leader；只读任务不受限`,
  };
}

function assertCanManageJob(detected, roster, meta) {
  if (isHostHuman(detected, roster)) return;
  const callerName = detected.name || detected.role;
  if (meta.parentName !== callerName) {
    fail(2, `越权：任务 ${meta.job} 归属 ${meta.parentName}，当前调用者为 ${callerName}`);
  }
}

function dirSizeBytes(dirPath) {
  if (!existsSync(dirPath)) return 0;
  let total = 0;
  const stack = [dirPath];
  while (stack.length > 0) {
    const cur = stack.pop();
    let entries;
    try {
      entries = readdirSync(cur, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const ent of entries) {
      const full = join(cur, ent.name);
      if (ent.isSymbolicLink()) continue;
      if (ent.isDirectory()) {
        stack.push(full);
      } else if (ent.isFile()) {
        try {
          total += statSync(full).size;
        } catch {
          // ignore
        }
      }
    }
  }
  return total;
}

function formatBytes(bytes) {
  const b = Number(bytes) || 0;
  if (b < 1024) return `${b} B`;
  if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KiB`;
  if (b < 1024 * 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(b / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

function listActiveRunningJobs(projectRoot) {
  const now = Date.now();
  const active = [];
  for (const m of listAllJobMetas(projectRoot)) {
    const pidAlive = Boolean(m.runnerPid && isPidAlive(m.runnerPid));
    const paneAlive = isBackendJobAlive(projectRoot, m);
    if (m.status === 'running' && (pidAlive || paneAlive)) {
      active.push(m);
      continue;
    }
    if (m.status === 'pending') {
      const createdMs = m.createdAt ? Date.parse(m.createdAt) : NaN;
      const fresh = Number.isFinite(createdMs) && now - createdMs < 15_000;
      if (paneAlive || pidAlive || fresh) {
        active.push(m);
      }
    }
  }
  return active;
}

/**
 * I-194（088 S13 / D7 + C159(d)）：派单选行纯函数（无 `fail` / 无 stderr，便于单测）。
 *
 * 先按 `--parent` / `--subcli` / 调用席位选行（越权与歧义判定与 087 完全一致），
 * **再只校验被选中的那一行**；表内其它不合法行只产出 `warnings` 文本，不拦截派发。
 * 返回 `{ ok: true, selected, parentMember, warnings }` 或 `{ ok: false, exitCode, message }`。
 * 注意：`selected` 必为 `roster.subclis` 里的元素引用（调用方据此定位 `rows[].index`）。
 */
export function selectSubcliRowForSpawn(roster, detected, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  if (!Array.isArray(roster?.subclis)) {
    return { ok: false, exitCode: 3, message: 'roster ## subcli 配置校验失败: subcli 列表必须为数组' };
  }
  const subclis = roster.subclis;
  if (subclis.length === 0) {
    return { ok: false, exitCode: 3, message: '当前项目未启用任何 subcli（ledger/roster.md ## subcli 为空）' };
  }
  const rosterMembers = Array.isArray(roster?.members) ? roster.members : [];
  // 非对象行不得让选行报 TypeError（旧实现在此之前就被整表校验挡住了）：跳过它们，
  // 选中它们时由下方逐行校验给出清晰的退 3。
  const subcliObjects = subclis.filter((r) => r && typeof r === 'object');
  const rowLabel = (r) => (r && typeof r === 'object' ? String(r.name ?? '(无名)') : '(非法条目)');

  const hostHuman = isHostHuman(detected, roster);
  if (options.parent && !hostHuman) {
    return { ok: false, exitCode: 2, message: '越权：仅宿主机 human（协作席位）可使用 --parent 参数' };
  }

  let selected = null;
  if (hostHuman) {
    if (options.parent) {
      const parentMember = rosterMembers.find((m) => m.name === options.parent && m.name !== 'human');
      if (!parentMember) {
        return { ok: false, exitCode: 3, message: `roster 无此父级成员 "${options.parent}"` };
      }
      const rows = subcliObjects.filter((r) => r.parentName === options.parent);
      if (rows.length === 0) {
        return { ok: false, exitCode: 3, message: `成员 "${options.parent}" 未启用 subcli` };
      }
      if (options.subcli) {
        selected = rows.find((r) => r.name === options.subcli) || null;
        if (!selected) {
          const other = subclis.find((r) => r.name === options.subcli);
          if (other) {
            return {
              ok: false,
              exitCode: 2,
              message: `越权/不匹配：subcli "${options.subcli}" 归属 ${other.parentName}，而非 ${options.parent}`,
            };
          }
          return { ok: false, exitCode: 3, message: `未找到 subcli "${options.subcli}"` };
        }
      } else if (rows.length === 1) {
        selected = rows[0];
      } else {
        return {
          ok: false,
          exitCode: 2,
          message: `成员 "${options.parent}" 启用了多个 subcli（${rows.map(rowLabel).join(', ')}），请指定 --subcli`,
        };
      }
    } else if (options.subcli) {
      selected = subclis.find((r) => r.name === options.subcli) || null;
      if (!selected) {
        return { ok: false, exitCode: 3, message: `未找到 subcli "${options.subcli}"` };
      }
    } else if (subclis.length === 1) {
      selected = subclis[0];
    } else {
      return {
        ok: false,
        exitCode: 2,
        message: `宿主机派活请指定 --parent 或 --subcli（可选：${subcliObjects.map(rowLabel).join(', ')}）`,
      };
    }
  } else {
    const callerName = detected?.name || detected?.role;
    const rows = subcliObjects.filter((r) => r.parentName === callerName);
    if (rows.length === 0) {
      return { ok: false, exitCode: 3, message: `席位 "${callerName}" 未启用 subcli` };
    }
    if (options.subcli) {
      selected = rows.find((r) => r.name === options.subcli) || null;
      if (!selected) {
        const other = subclis.find((r) => r.name === options.subcli);
        if (other) {
          return {
            ok: false,
            exitCode: 2,
            message: `越权：subcli "${options.subcli}" 归属 ${other.parentName}，当前调用者为 ${callerName}`,
          };
        }
        return { ok: false, exitCode: 3, message: `未找到 subcli "${options.subcli}"` };
      }
    } else if (rows.length === 1) {
      selected = rows[0];
    } else {
      return {
        ok: false,
        exitCode: 2,
        message: `席位 "${callerName}" 启用了多个 subcli（${rows.map(rowLabel).join(', ')}），请指定 --subcli`,
      };
    }
  }

  // 只校验被选中的那一行（I-194 根因：旧实现先整表校验，任一行不合法即全局 fail）。
  const validation = validateSubcliRows(rosterMembers, subclis);
  const rowsReport = Array.isArray(validation.rows) ? validation.rows : [];
  const selectedIndex = subclis.indexOf(selected);
  const selectedEntry = rowsReport.find((r) => r.index === selectedIndex) || null;
  const selectedErrors = selectedEntry?.errors ?? [];

  // 其余不合法行只告警，不拦截本次派发。
  const warnings = [];
  for (const entry of rowsReport) {
    if (entry.index === selectedIndex || entry.ok) continue;
    const rowName = entry.row && typeof entry.row === 'object' ? String(entry.row.name ?? '(无名)') : '(非法条目)';
    const parentLabel = entry.row && typeof entry.row === 'object' ? String(entry.row.parentName ?? '—') : '—';
    warnings.push(`subcli[${entry.index}] ${rowName}（父级 ${parentLabel}）不合法，已跳过：${entry.errors.join('；')}`);
  }

  if (selectedErrors.length > 0) {
    const label = selected && typeof selected === 'object' ? String(selected.name ?? '(无名)') : '(非法条目)';
    return {
      ok: false,
      exitCode: 3,
      message: `subcli "${label}" 配置不合法（subcli[${selectedIndex}]）：${selectedErrors.join('；')}`,
    };
  }

  const statusTrim = String(selected.status || '').trim();
  if (statusTrim === '⏸' || statusTrim === 'disabled' || statusTrim === 'off') {
    return { ok: false, exitCode: 3, message: `subcli "${selected.name}" 当前已暂停（状态 ${statusTrim}）` };
  }

  const parentMember = rosterMembers.find((m) => (m.name || m.role) === selected.parentName) || null;
  return { ok: true, selected, parentMember, warnings };
}

function resolveSubcliRowForSpawn(roster, detected, opts) {
  const picked = selectSubcliRowForSpawn(roster, detected, opts);
  if (!picked.ok) {
    fail(picked.exitCode, picked.message);
  }
  for (const warning of picked.warnings) {
    process.stderr.write(`[subcli] 警告：${warning}\n`);
  }
  return { row: picked.selected, parentMember: picked.parentMember };
}

function readCardWithFallback(projectRoot, meta) {
  const paths = jobPaths(projectRoot, meta.job);
  if (existsSync(paths.card)) {
    try {
      return readFileSync(paths.card, 'utf8');
    } catch {
      // fallback
    }
  }
  return formatCardMarkdown(meta, {
    projectRoot,
    finalText: '',
    subcliScriptPath: SELF_PATH,
  });
}

function isTerminalStatus(status) {
  return Boolean(status && status !== 'pending' && status !== 'running');
}

/**
 * Stage 084 S1 (I-170 / D1): 派单（spawn / run / resume）成功登记任务后，
 * 原子改写父席位状态文件 work/status/<parentName>.md 首行为 `⏳等待：subcli <jobId>`，
 * 其余行逐字节保留；状态文件不存在时跳过不建；写失败仅输出 stderr 警告、不影响派单。
 */
function markParentWaitingStatus(projectRoot, parentName, jobId) {
  assertWritableRoot(projectRoot, 'subcli.parentStatus');
  const name = String(parentName || '').trim();
  if (!name || !jobId) return;
  const statusPath = join(projectRoot, 'work', 'status', `${name}.md`);
  if (!existsSync(statusPath)) return;
  const tmpPath = join(
    dirname(statusPath),
    `.${name}.md.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
  );
  try {
    const raw = readFileSync(statusPath, 'utf8');
    const nlIdx = raw.indexOf('\n');
    const newFirst = `⏳等待：subcli ${jobId}`;
    let next;
    if (nlIdx === -1) {
      next = raw.endsWith('\r') ? `${newFirst}\r` : newFirst;
    } else {
      const firstEnding = nlIdx > 0 && raw[nlIdx - 1] === '\r' ? '\r\n' : '\n';
      next = `${newFirst}${firstEnding}${raw.slice(nlIdx + 1)}`;
    }
    writeFileSync(tmpPath, next, 'utf8');
    renameSync(tmpPath, statusPath);
  } catch (err) {
    try { unlinkSync(tmpPath); } catch { /* ignore */ }
    process.stderr.write(`[subcli] 警告：更新父席位状态文件失败（${name}）：${err?.message || err}\n`);
  }
}

async function handleSpawnOrRun(subcmd, opts) {
  if (!opts.task) {
    fail(2, `缺少必填参数 --task <file>`);
  }

  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);
  const { row, parentMember } = resolveSubcliRowForSpawn(roster, detected, opts);

  let waitSeconds = DEFAULT_WAIT_SECONDS;
  if (subcmd === 'run' && opts.wait !== undefined) {
    const n = Number(opts.wait);
    if (!Number.isFinite(n) || n < 0) {
      fail(2, `--wait 必须为非负秒数，收到: "${opts.wait}"`);
    }
    waitSeconds = n;
  }

  let task;
  try {
    task = loadTaskFile(opts.task, {
      projectRoot,
      roleOverride: opts.role,
      defaultTimeoutMinutes: roster.subcliConfig?.timeoutMinutes ?? 60,
    });
  } catch (err) {
    fail(2, `任务单解析失败: ${err?.message || err}`);
  }

  // 088 S12（D5）：闸门统一入口，spawn / run / worktree 共用（闸门实现只在 checkKickoffGate 一处）。
  requireKickoffGate(projectRoot, roster, detected, task.role);

  // codinghub subcli 单源能力策略前置闸门：在创建任务目录 / worktree 之前校验，越权联网零残留拒绝。
  const parentPosition = String(parentMember?.position || '').trim() || 'default';
  const scForPolicy = getSubcliSpec(row.cli);
  const adapterForPolicy = scForPolicy?.adapter || row.cli;
  let resolvedPolicy;
  try {
    resolvedPolicy = resolveSubcliPolicy({
      parentPosition,
      role: task.role,
      adapter: adapterForPolicy,
      taskNetwork: task.network ?? null,
      projectRoot,
    });
  } catch (err) {
    fail(2, err?.message || String(err));
  }
  if (!resolvedPolicy.ok) {
    fail(2, resolvedPolicy.error);
  }

  const rustInfo = detectRustTask(task);

  const maxRunning = Number(roster.subcliConfig?.maxRunning) || 4;
  const active = listActiveRunningJobs(projectRoot);
  if (active.length >= maxRunning) {
    fail(
      5,
      `达到并发上限 (${active.length}/${maxRunning})，当前在跑任务：${active.map((j) => j.job).join(', ')}`,
    );
  }

  if (task.role === 'write') {
    const openWrites = listAllJobMetas(projectRoot).filter((m) => (
      m.role === 'write'
      && m.status !== 'merged'
      && m.status !== 'discarded'
      && m.status !== 'rolled_back'
      && Boolean(m.worktree)
      && existsSync(m.worktree)
    ));
    const maxWrite = Number(roster.subcliConfig?.maxWrite) || 3;
    if (openWrites.length >= maxWrite) {
      fail(
        5,
        `达到写任务并发上限 (${openWrites.length}/${maxWrite})，未收口写任务：${describeOpenWriteJobs(openWrites)}。` +
        '请先 merge 或 discard 释放名额后再派发。',
      );
    }
    if (rustInfo.rust) {
      const occupiedRust = openWrites.filter(isRustJobMeta);
      if (occupiedRust.length > 0) {
        fail(
          5,
          `Rust 任务独占：未收口 Rust 写任务 ${describeOpenWriteJobs(occupiedRust)}。` +
          '请先 merge 或 discard 占用者后再派发 Rust 任务。',
        );
      }
    }
  }

  const jobId = generateJobId(projectRoot, row.name);
  let wtRes = null;
  let worktreePort = null;
  if (task.role === 'write') {
    const repoDir = resolve(projectRoot, task.repo);
    const configuredSeeds = roster.subcliConfig?.worktreeSeed;
    const seeds = Array.isArray(configuredSeeds) && configuredSeeds.length > 0 ? configuredSeeds : 'auto';
    try {
      worktreePort = await allocateFreePort();
    } catch (err) {
      fail(4, `分配 codinghub worktree 端口失败: ${err?.message || err}`);
    }
    wtRes = createWorktree({
      projectRoot,
      repoDir,
      jobId,
      allowDirtyBase: Boolean(opts.allowDirtyBase),
      seeds,
      port: worktreePort,
      setupHook: roster.subcliConfig?.worktreeSetup || '',
    });
    if (!wtRes.ok) {
      fail(wtRes.exitCode || 4, wtRes.detail || '创建 worktree 失败');
    }
  }

  // Stage 134 S1a：spawn 时按 C535 优先级解析双终端后端，backend/backendReason 写入 meta.json。
  const { backend: backendName, backendReason } = resolveSubcliBackend(roster, process.env);
  const parentTermValue = (parentMember?.hcTerm && parentMember.hcTerm !== '—') ? parentMember.hcTerm : (row.parentTerm || '—');
  const parentNativeIdValue = (parentMember?.nativeId && parentMember.nativeId !== '—') ? parentMember.nativeId : '—';
  const tmuxSocket = resolveSubcliTmuxSocket(process.env);
  const tmuxSession = SUBCLI_TMUX_SESSION;
  const tmuxWindow = tmuxWindowName(projectRoot, row.parentName);
  const herdrLabels = { kind: 'subcli', job: jobId, project: basename(projectRoot) };
  const paths = jobPaths(projectRoot, jobId);
  const meta = {
    job: jobId,
    subcli: row.name,
    parentName: row.parentName,
    parentTerm: parentTermValue,
    parentNativeId: parentNativeIdValue,
    backend: backendName,
    backendReason,
    parentPosition,
    network: task.network ?? null,
    effectiveNetwork: resolvedPolicy.network,
    cli: row.cli,
    model: row.model,
    effort: row.effort || '',
    role: task.role,
    title: task.title,
    rust: rustInfo.rust,
    rustReason: rustInfo.rustReason,
    cwd: task.role === 'write' ? wtRes.worktreeDir : task.cwd,
    repo: task.repo,
    worktree: wtRes ? wtRes.worktreeDir : null,
    branch: wtRes ? wtRes.branch : null,
    baseSha: wtRes ? wtRes.baseSha : null,
    baseBranch: wtRes ? wtRes.baseBranch : null,
    seededPaths: wtRes ? wtRes.seededPaths : [],
    dirtyBase: wtRes ? Boolean(wtRes.dirtyBase) : false,
    worktreePort: task.role === 'write'
      ? (Number.isInteger(wtRes?.worktreePort) && wtRes.worktreePort > 0 ? wtRes.worktreePort : worktreePort)
      : null,
    worktreeSetup: task.role === 'write' ? (roster.subcliConfig?.worktreeSetup || null) : null,
    worktreeTeardown: task.role === 'write' ? (roster.subcliConfig?.worktreeTeardown || null) : null,
    status: 'pending',
    reason: null,
    attempts: 0,
    maxAttempts: Number(roster.subcliConfig?.maxAttempts) || 3,
    timeoutMinutes: task.timeoutMinutes,
    stallMinutes: Number(roster.subcliConfig?.stallMinutes) || 10,
    verify: task.verify,
    files: task.files,
    sessionId: null,
    runnerPid: null,
    childPid: null,
    tmuxSocket: backendName === 'tmux' ? tmuxSocket : null,
    tmuxSession: backendName === 'tmux' ? tmuxSession : null,
    tmuxWindow: backendName === 'tmux' ? tmuxWindow : null,
    tmuxPaneId: null,
    tmuxTarget: backendName === 'tmux' ? `${tmuxSession}:${tmuxWindow}` : null,
    ...(backendName === 'herdr'
      ? {
        herdrAddress: null,
        herdrName: null,
        herdrParent: validHerdrParentTerm(parentTermValue),
        herdrLabels,
      }
      : {}),
    createdAt: new Date().toISOString(),
    startedAt: null,
    endedAt: null,
    notify: 'none',
    mailId: null,
    usage: {
      input: 0,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      totalTokens: 0,
      cost: 0,
    },
    verifyResults: [],
    outOfScopeFiles: [],
    changedFiles: [],
    diffStat: '',
    errorMessage: null,
    resumeMessage: null,
  };

  try {
    initJobDirectory(projectRoot, meta, task.rawText);
    if (subcmd === 'run') {
      writeWaitLock(paths.dir, process.pid);
    }

    const runnerCwd = task.role === 'write'
      ? wtRes.worktreeDir
      : resolve(projectRoot, task.cwd);

    const started = getBackend(backendName).spawn({
      projectRoot,
      jobId,
      parentName: row.parentName,
      parentTerm: parentTermValue,
      cwd: runnerCwd,
      argv: [process.execPath, SELF_PATH, '_pane', jobId, '--project-root', projectRoot],
      env: process.env,
      labels: backendName === 'herdr' ? { ...herdrLabels } : undefined,
    });
    try {
      withJobLock(paths.dir, () => {
        const cur = readJobMeta(paths.dir);
        if (!cur) return;
        if (backendName === 'herdr') {
          const loc = started.locator || {};
          writeJobMeta(paths.dir, {
            ...cur,
            backend: backendName,
            backendReason,
            herdrAddress: loc.address ?? null,
            herdrName: loc.name ?? null,
            herdrParent: validHerdrParentTerm(parentTermValue),
            herdrLabels: loc.labels ?? { ...herdrLabels },
          });
        } else {
          const loc = started.locator || {};
          writeJobMeta(paths.dir, {
            ...cur,
            tmuxSocket: loc.tmuxSocket ?? loc.socket,
            tmuxSession: loc.tmuxSession ?? loc.session,
            tmuxWindow: loc.tmuxWindow ?? loc.window,
            tmuxPaneId: loc.tmuxPaneId ?? loc.paneId ?? null,
            tmuxTarget: loc.tmuxTarget ?? loc.target,
          });
        }
      });
    } catch {
      // 终端坐标落盘失败不阻断已启动任务
    }
  } catch (err) {
    if (subcmd === 'run') {
      try { removeWaitLock(paths.dir); } catch { /* ignore */ }
    }
    if (wtRes) {
      try {
        discardJob({
          repoDir: resolve(projectRoot, task.repo),
          worktreeDir: wtRes.worktreeDir,
          branch: wtRes.branch,
          jobId,
          worktreePort: Number.isInteger(wtRes.worktreePort) && wtRes.worktreePort > 0 ? wtRes.worktreePort : worktreePort,
          teardownHook: roster.subcliConfig?.worktreeTeardown || '',
        });
      } catch {
        // ignore rollback failure
      }
    }
    try {
      withJobLock(paths.dir, () => {
        const cur = readJobMeta(paths.dir);
        if (cur) {
          writeJobMeta(paths.dir, {
            ...cur,
            status: 'failed',
            reason: 'launch_failed',
            errorMessage: err?.message || String(err),
            endedAt: new Date().toISOString(),
          });
        }
      });
    } catch {
      // ignore
    }
    fail(4, `启动 subcli 任务失败: ${err?.message || err}`);
  }

  markParentWaitingStatus(projectRoot, row.parentName, jobId);

  if (subcmd === 'spawn') {
    process.stdout.write(`${jobId}\n${paths.card}\n`);
    return;
  }

  // run --wait：轮询至终态或超时
  const waitMsEnv = Number(process.env.CODINGHUB_SUBCLI_WAIT_MS);
  const waitMs = (opts.wait === undefined && Number.isFinite(waitMsEnv) && waitMsEnv >= 0)
    ? waitMsEnv
    : Math.round(waitSeconds * 1000);
  const pollMs = Math.max(20, Number(process.env.CODINGHUB_SUBCLI_WAIT_POLL_MS) || 80);
  const deadline = Date.now() + waitMs;

  for (;;) {
    let cur = null;
    try {
      cur = readJobMeta(paths.dir);
    } catch {
      cur = null;
    }
    if (cur && isTerminalStatus(cur.status)) {
      try { removeWaitLock(paths.dir); } catch { /* ignore */ }
      process.stdout.write(readCardWithFallback(projectRoot, cur));
      return;
    }

    if (Date.now() >= deadline) {
      const outcome = withJobLock(paths.dir, () => {
        removeWaitLock(paths.dir);
        const latest = readJobMeta(paths.dir);
        if (latest && isTerminalStatus(latest.status)) {
          return { finished: true, meta: latest };
        }
        return { finished: false, meta: latest };
      });
      if (outcome.finished) {
        process.stdout.write(readCardWithFallback(projectRoot, outcome.meta));
      } else {
        process.stdout.write(`仍在运行 ${jobId}，完成后邮局通知\n`);
      }
      return;
    }

    const remain = deadline - Date.now();
    sleepSyncMs(Math.min(pollMs, Math.max(10, remain)));
  }
}

/**
 * 开工闸门统一入口：spawn / run / worktree 共用，未登记开工即退出 6。
 * 闸门判定本体仍在 checkKickoffGate（纯函数，便于单测）；此处只负责报错退出。
 */
function requireKickoffGate(projectRoot, roster, detected, role) {
  const kickoffGate = checkKickoffGate({ projectRoot, roster, detected, role });
  if (!kickoffGate.ok) fail(6, kickoffGate.message);
}

async function handleResume(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs resume <job> (--message <text> | --message-file <f>)');
  }
  let msg = '';
  if (opts.message !== undefined && opts.messageFile !== undefined) {
    fail(2, '--message 与 --message-file 不能同时指定');
  }
  if (opts.message !== undefined) {
    msg = String(opts.message).trim();
  } else if (opts.messageFile !== undefined) {
    const f = resolve(opts.messageFile);
    if (!existsSync(f)) fail(2, `消息文件不存在: ${opts.messageFile}`);
    msg = readFileSync(f, 'utf8').trim();
  } else {
    fail(2, 'resume 必须提供 --message <text> 或 --message-file <f>');
  }
  if (!msg) {
    fail(2, 'resume 消息内容不能为空');
  }

  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const paths = jobPaths(projectRoot, jobId);
  const meta = readJobMeta(paths.dir);
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  assertCanManageJob(detected, roster, meta);

  if (meta.status === 'merged' || meta.status === 'discarded' || meta.status === 'rolled_back') {
    fail(4, `任务 ${jobId} 状态为 ${meta.status}，无法续接`);
  }

  if (isNativeCopyJob(meta)) {
    fail(4, `任务 ${jobId} 为副本任务（无会话），请在副本内施工后 merge / discard`);
  }

  if (meta.status === 'running' || isPidAlive(meta.runnerPid) || isBackendJobAlive(projectRoot, meta)) {
    fail(4, `任务 ${jobId} 仍在运行中，必须等 runner 退出后再 resume`);
  }

  if (meta.role === 'write') {
    if (!meta.worktree || !existsSync(meta.worktree)) {
      fail(4, `任务 ${jobId} 的 worktree 不存在（${meta.worktree || '无'}），无法续接`);
    }
  }

  const isReviewResume = meta.status === 'done';
  const prevReviewResumes = Number(meta.reviewResumes) || 0;
  if (isReviewResume && prevReviewResumes >= 2) {
    fail(
      4,
      `任务 ${jobId} 已达审 diff 打回上限（2 次），请先 discard 后拆小重派。`,
    );
  }

  const maxRunning = Number(roster.subcliConfig?.maxRunning) || 4;
  const active = listActiveRunningJobs(projectRoot);
  if (active.length >= maxRunning) {
    fail(
      5,
      `达到并发上限 (${active.length}/${maxRunning})，当前在跑任务：${active.map((j) => j.job).join(', ')}`,
    );
  }

  const updated = withJobLock(paths.dir, () => {
    const cur = readJobMeta(paths.dir);
    if (!cur) fail(4, `未找到任务 ${jobId}`);
    if (cur.status === 'running' || isPidAlive(cur.runnerPid) || isBackendJobAlive(projectRoot, cur)) {
      fail(4, `任务 ${jobId} 仍在运行中，无法续接`);
    }
    const curIsReviewResume = cur.status === 'done';
    const curPrevReviewResumes = Number(cur.reviewResumes) || 0;
    if (curIsReviewResume && curPrevReviewResumes >= 2) {
      fail(
        4,
        `任务 ${jobId} 已达审 diff 打回上限（2 次），请先 discard 后拆小重派。`,
      );
    }
    const next = {
      ...cur,
      // codinghub subcli 策略字段从已有 meta.json 原样保留，不被 resume 覆盖丢失。
      parentPosition: cur.parentPosition || 'default',
      network: cur.network ?? null,
      status: 'pending',
      reason: null,
      endedAt: null,
      attempts: 0,
      ...(curIsReviewResume ? { reviewResumes: curPrevReviewResumes + 1 } : {}),
      runnerPid: null,
      childPid: null,
      notify: 'none',
      mailId: null,
      resumeMessage: msg,
      resumedAt: new Date().toISOString(),
    };
    writeJobMeta(paths.dir, next);
    return next;
  });

  const runnerCwd = updated.role === 'write'
    ? updated.worktree
    : resolve(projectRoot, updated.cwd || 'repo');

  // Stage 134 S1a：resume 沿用任务原 backend（按 meta.backend，老任务 tmux），不按当前 roster/env 重解析。
  const { name: resumeBackendName, backend: resumeBackend } = backendForMeta(updated);
  const resumeHerdrLabels = { kind: 'subcli', job: jobId, project: basename(projectRoot) };
  const started = resumeBackend.spawn({
    projectRoot,
    jobId,
    parentName: updated.parentName,
    parentTerm: updated.parentTerm,
    cwd: runnerCwd,
    argv: [process.execPath, SELF_PATH, '_pane', jobId, '--project-root', projectRoot],
    env: process.env,
    labels: resumeBackendName === 'herdr' ? { ...resumeHerdrLabels } : undefined,
  });
  try {
    withJobLock(paths.dir, () => {
      const cur = readJobMeta(paths.dir);
      if (!cur) return;
      if (resumeBackendName === 'herdr') {
        const loc = started.locator || {};
        writeJobMeta(paths.dir, {
          ...cur,
          herdrAddress: loc.address ?? null,
          herdrName: loc.name ?? null,
          herdrParent: validHerdrParentTerm(updated.parentTerm),
          herdrLabels: loc.labels ?? { ...resumeHerdrLabels },
        });
      } else {
        const loc = started.locator || {};
        writeJobMeta(paths.dir, {
          ...cur,
          tmuxSocket: loc.tmuxSocket ?? loc.socket,
          tmuxSession: loc.tmuxSession ?? loc.session,
          tmuxWindow: loc.tmuxWindow ?? loc.window,
          tmuxPaneId: loc.tmuxPaneId ?? loc.paneId ?? null,
          tmuxTarget: loc.tmuxTarget ?? loc.target,
        });
      }
    });
  } catch {
    // 终端坐标落盘失败不阻断已启动任务
  }

  markParentWaitingStatus(projectRoot, updated.parentName, jobId);

  process.stdout.write(`resumed ${jobId}\n`);
}

async function handleStatus(opts, positional) {
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const targetJob = positional[1] || null;
  const cargoBytes = dirSizeBytes(cargoTargetDirFor(projectRoot));

  const enrich = (m, { forText = false } = {}) => {
    const copy = isNativeCopyJob(m);
    const pidAlive = Boolean(m.runnerPid && isPidAlive(m.runnerPid));
    // Stage 134 S1a：按 meta.backend 判活（老任务无 backend 按 tmux）；--json 原样带出 backend/backendReason。
    const backendName = backendNameOfMeta(m);
    let paneInfo = null;
    let paneAlive = false;
    if (!copy) {
      if (backendName === 'herdr') {
        const { backend } = backendForMeta(m);
        paneAlive = backend.alive({ ...backend.locate(m), projectRoot });
        paneInfo = {
          socket: m.tmuxSocket ?? null,
          session: m.tmuxSession ?? null,
          window: m.tmuxWindow ?? null,
          paneId: m.tmuxPaneId ?? null,
          matched: false,
        };
      } else {
        // 副本任务没有 tmux 窗口：直接给空坐标，绝不回退按父席位窗口名探测（否则会把父席位的窗口误判为存活）。
        paneInfo = tmuxPaneInfoForMeta(projectRoot, m);
        paneAlive = paneInfo.alive;
      }
    }
    const orphaned = m.status === 'running' && !pidAlive && !paneAlive;
    const rawDisplay = orphaned ? 'orphaned' : m.status;
    return {
      ...m,
      backend: backendName,
      backendReason: m.backendReason ?? null,
      tmuxSocket: paneInfo ? paneInfo.socket : null,
      tmuxSession: paneInfo ? paneInfo.session : null,
      tmuxWindow: paneInfo ? paneInfo.window : null,
      tmuxPaneId: paneInfo ? (paneInfo.paneId || m.tmuxPaneId || null) : (m.tmuxPaneId || null),
      tmuxPaneMatched: paneInfo ? paneInfo.matched : false,
      tmuxPaneAlive: paneAlive,
      runnerAlive: pidAlive,
      paneAlive,
      windowAlive: paneAlive,
      orphaned,
      displayStatus: (forText && m.status === 'worktree') ? '副本' : rawDisplay,
    };
  };

  const formatTmuxSummary = (j) => {
    if (j.backend === 'herdr') return j.herdrName || j.herdrAddress || j.job;
    if (!j.tmuxSession || !j.tmuxWindow) return '—';
    const pane = j.tmuxPaneId ? ` ${j.tmuxPaneId}` : '';
    return `${j.tmuxSession}/${j.tmuxWindow}${pane}`;
  };

  if (targetJob) {
    if (!isValidJobId(targetJob)) {
      fail(4, `非法任务号: ${targetJob}`);
    }
    const meta = readJobMeta(jobDirFor(projectRoot, targetJob));
    if (!meta) {
      fail(4, `未找到任务 ${targetJob}`);
    }
    const enriched = enrich(meta, { forText: !opts.json });
    if (opts.json) {
      process.stdout.write(`${JSON.stringify({ job: enriched, cargoTargetBytes: cargoBytes }, null, 2)}\n`);
    } else {
      process.stdout.write(
        `${enriched.job}\t${enriched.displayStatus}\t${enriched.role}\t${enriched.subcli}(${enriched.parentName})\t${enriched.cli}/${enriched.model}\tattempts=${enriched.attempts}/${enriched.maxAttempts}\treason=${enriched.reason || '—'}\n`,
      );
      if (isNativeCopyJob(enriched)) {
        process.stdout.write(`tmux: —（副本任务，无窗口）\nworktree: ${enriched.worktree || '—'}\n`);
      } else if (enriched.backend === 'herdr') {
        process.stdout.write(
          `herdr: address=${enriched.herdrAddress || '—'} name=${enriched.herdrName || '—'}（hc read ${enriched.herdrAddress || enriched.herdrName || enriched.job}）\n`,
        );
      } else {
        process.stdout.write(
          `tmux: socket=${enriched.tmuxSocket} session=${enriched.tmuxSession} window=${enriched.tmuxWindow} pane=${enriched.tmuxPaneId || '—'}\n`,
        );
      }
      process.stdout.write(`cargo-target: ${formatBytes(cargoBytes)}\n`);
    }
    return;
  }

  const hostHuman = isHostHuman(detected, roster);
  const callerName = detected.name || detected.role;
  const all = listAllJobMetas(projectRoot).map((m) => enrich(m, { forText: !opts.json }));
  const filtered = (opts.all || hostHuman)
    ? all
    : all.filter((m) => m.parentName === callerName);

  if (opts.json) {
    process.stdout.write(`${JSON.stringify({ jobs: filtered, cargoTargetBytes: cargoBytes }, null, 2)}\n`);
    return;
  }

  if (filtered.length === 0) {
    process.stdout.write(`（无任务）\ncargo-target: ${formatBytes(cargoBytes)}\n`);
    return;
  }

  process.stdout.write('任务号\t状态\t角色\tsubcli(父级)\tCLI/模型\t尝试\t原因\ttmux\n');
  for (const j of filtered) {
    process.stdout.write(
      `${j.job}\t${j.displayStatus}\t${j.role}\t${j.subcli}(${j.parentName})\t${j.cli}/${j.model}\t${j.attempts}/${j.maxAttempts}\t${j.reason || '—'}\t${formatTmuxSummary(j)}\n`,
    );
  }
  process.stdout.write(`cargo-target: ${formatBytes(cargoBytes)}\n`);
}

async function handleCancel(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(4, '用法：subcli.mjs cancel <job>');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const paths = jobPaths(projectRoot, jobId);
  const meta = readJobMeta(paths.dir);
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  assertCanManageJob(detected, roster, meta);

  const runnerAlive = Boolean(meta.runnerPid && isPidAlive(meta.runnerPid));
  // Stage 134 S1a：按 meta.backend 判活/杀终端（老任务 tmux 兼容）；panePid 仅 tmux 任务有。
  const paneInfo = backendNameOfMeta(meta) === 'tmux' ? tmuxPaneInfoForMeta(projectRoot, meta) : null;
  const paneAlive = paneInfo ? paneInfo.alive : isBackendJobAlive(projectRoot, meta);

  if (isNativeCopyJob(meta)) {
    fail(4, `任务 ${jobId} 为副本任务，请用 discard`);
  }

  if (meta.status === 'cancelled' && !runnerAlive && !paneAlive) {
    process.stdout.write(`cancelled ${jobId}\n`);
    return;
  }
  if (isTerminalStatus(meta.status) && !runnerAlive && !paneAlive) {
    fail(4, `任务 ${jobId} 已终态（${meta.status}），无法取消`);
  }

  // 先在 .lock/ 下置为 cancelled，确保 runner 绝不投信
  const snapshot = withJobLock(paths.dir, () => {
    const cur = readJobMeta(paths.dir);
    const next = {
      ...cur,
      status: 'cancelled',
      reason: 'cancelled',
      cancelledAt: cur.cancelledAt || new Date().toISOString(),
      notify: 'none',
      mailId: null,
    };
    writeJobMeta(paths.dir, next);
    return cur;
  });

  const killTasks = [];
  if (snapshot.childPid && isPidAlive(snapshot.childPid)) {
    killTasks.push(killProcessGroup(snapshot.childPid, 500));
  }
  if (snapshot.runnerPid && isPidAlive(snapshot.runnerPid)) {
    killTasks.push(killProcessGroup(snapshot.runnerPid, 500));
  }
  if (paneInfo?.panePid && paneInfo.panePid !== snapshot.runnerPid && isPidAlive(paneInfo.panePid)) {
    killTasks.push(killProcessGroup(paneInfo.panePid, 500));
  }
  await Promise.all(killTasks);
  const snapshotBackend = backendForMeta(snapshot).backend;
  snapshotBackend.kill({ ...snapshotBackend.locate(snapshot), projectRoot });

  withJobLock(paths.dir, () => {
    const cur = readJobMeta(paths.dir);
    if (cur) {
      writeJobMeta(paths.dir, {
        ...cur,
        status: 'cancelled',
        reason: 'cancelled',
        runnerPid: null,
        childPid: null,
        endedAt: cur.endedAt || new Date().toISOString(),
        notify: 'none',
        mailId: null,
      });
    }
  });

  process.stdout.write(`cancelled ${jobId}\n`);
}

async function handleMerge(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs merge <job> [--message <m>] [--force]');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const paths = jobPaths(projectRoot, jobId);
  const meta = readJobMeta(paths.dir);
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  assertCanManageJob(detected, roster, meta);

  if (meta.role !== 'write') {
    fail(4, `任务 ${jobId} 为 read 角色，无 worktree 分支可合并`);
  }

  if (meta.status === 'running' || isPidAlive(meta.runnerPid) || isBackendJobAlive(projectRoot, meta)) {
    fail(4, `任务 ${jobId} 仍在运行中，禁止合并`);
  }

  // D5 副本任务：worktree 内改动可能尚未提交 ⇒ 先自动提交（主题 = 任务标题，保留 Subcli-Job 尾注）再 mergeJob。
  let copyCommit = null;
  if (isNativeCopyJob(meta)) {
    if (!meta.worktree || !existsSync(meta.worktree)) {
      fail(4, `副本 ${jobId} 的 worktree 不存在（${meta.worktree || '无'}），无法合并`);
    }
    const dirtyRes = worktreeHasPendingChanges(meta.worktree);
    if (!dirtyRes.ok) fail(dirtyRes.exitCode || 4, dirtyRes.detail || '检查副本改动失败');
    if (dirtyRes.dirty) {
      const commitRes = commitWorktree({
        worktreeDir: meta.worktree,
        jobId: meta.job,
        subcliName: meta.parentName || meta.subcli,
        title: meta.title || meta.job,
        seededPaths: Array.isArray(meta.seededPaths) ? meta.seededPaths : [],
      });
      if (!commitRes.ok) fail(commitRes.exitCode || 4, commitRes.detail || '提交副本改动失败');
      copyCommit = commitRes;
    }
  }

  const res = mergeJob({
    repoDir: resolve(projectRoot, meta.repo || 'repo'),
    worktreeDir: meta.worktree,
    jobId: meta.job,
    branch: meta.branch,
    baseBranch: meta.baseBranch,
    title: meta.title,
    message: opts.message,
    force: Boolean(opts.force),
    status: meta.status,
    worktreePort: meta.worktreePort ?? null,
    teardownHook: meta.worktreeTeardown || '',
  });
  if (!res.ok) {
    fail(res.exitCode || 4, res.detail || '合并失败');
  }

  const mismatchedRustFiles = Array.isArray(copyCommit?.changedFiles)
    ? copyCommit.changedFiles.filter((f) => isRustFilePath(f))
    : (Array.isArray(meta.changedFiles) ? meta.changedFiles.filter((f) => isRustFilePath(f)) : []);
  let rustMismatchWarning = null;
  if (!meta.rust && mismatchedRustFiles.length > 0) {
    rustMismatchWarning =
      `任务 ${jobId} 未标记为 Rust 却改动了 Rust 文件（${mismatchedRustFiles.join(', ')}），` +
      '请注意并发 Rust 编译缓存隔离';
    process.stderr.write(`[subcli] 警告：${rustMismatchWarning}\n`);
    if (existsSync(paths.result)) {
      try {
        const resultRaw = readFileSync(paths.result, 'utf8');
        if (!resultRaw.includes(rustMismatchWarning)) {
          const sep = resultRaw.endsWith('\n') ? '' : '\n';
          appendFileSync(paths.result, `${sep}\n\n## ⚠️ Rust 误判警告\n\n- ${rustMismatchWarning}\n`, 'utf8');
        }
      } catch (err) {
        process.stderr.write(`[subcli] 警告：写入 result.md Rust 误判警告失败：${err?.message || err}\n`);
      }
    }
  }

  withJobLock(paths.dir, () => {
    const cur = readJobMeta(paths.dir);
    writeJobMeta(paths.dir, {
      ...cur,
      status: 'merged',
      mergedSha: res.mergedSha,
      mergedAt: new Date().toISOString(),
      diffStat: res.diffStat || cur.diffStat,
      checkpoint: res.checkpoint ?? null,
      ...(copyCommit?.committed
        ? { changedFiles: copyCommit.changedFiles, commitSha: copyCommit.commitSha }
        : {}),
      ...(rustMismatchWarning ? { rustMismatchWarning } : {}),
    });
  });

  process.stdout.write(
    res.noChanges
      ? `merged ${jobId} (no changes)\n`
      : `merged ${jobId} -> ${res.mergedSha} (${res.diffStat || 'ok'})\n`,
  );
}

async function handleRollback(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs rollback <job> [--dry-run] [--message <m>] [--json]');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const paths = jobPaths(projectRoot, jobId);
  const meta = readJobMeta(paths.dir);
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  assertCanManageJob(detected, roster, meta);

  if (meta.role !== 'write') {
    fail(4, `任务 ${jobId} 为 read 角色，无可回滚提交`);
  }
  if (meta.status === 'rolled_back') {
    fail(4, `任务 ${jobId} 已回滚（rollbackSha=${meta.rollbackSha || '未知'}），请勿重复回滚`);
  }
  if (meta.status !== 'merged') {
    fail(4, `任务 ${jobId} 状态为 ${meta.status}（非 merged），无法回滚`);
  }
  if (!meta.mergedSha) {
    fail(4, `任务 ${jobId} 无 mergedSha（空合并或记录缺失），无法回滚`);
  }

  const res = rollbackJob({
    repoDir: resolve(projectRoot, meta.repo || 'repo'),
    jobId: meta.job,
    mergedSha: meta.mergedSha,
    baseBranch: meta.checkpoint?.branch || meta.baseBranch || null,
    dryRun: Boolean(opts.dryRun),
    message: opts.message || null,
  });
  if (!res.ok) {
    fail(res.exitCode || 4, res.detail || '回滚失败');
  }

  let rolledBackAt = null;
  let rolledBackBy = null;
  if (!opts.dryRun) {
    rolledBackAt = new Date().toISOString();
    rolledBackBy = detected.name || detected.role;
    withJobLock(paths.dir, () => {
      const cur = readJobMeta(paths.dir);
      writeJobMeta(paths.dir, {
        ...cur,
        status: 'rolled_back',
        rollbackSha: res.rollbackSha,
        rolledBackAt,
        rolledBackBy,
        rollbackDiffStat: res.diffStat || '',
      });
    });
  }

  if (opts.json) {
    process.stdout.write(`${JSON.stringify({
      ok: true,
      job: jobId,
      ...res,
      ...(opts.dryRun ? {} : { status: 'rolled_back', rolledBackAt, rolledBackBy }),
    }, null, 2)}\n`);
    return;
  }
  if (opts.dryRun) {
    process.stdout.write(
      `dry-run rollback ${jobId} (${res.mergedSha}): cleanRevert=${res.cleanRevert} files=${res.files.length} (${res.diffStat || 'ok'})\n`,
    );
    return;
  }
  process.stdout.write(
    `rolled back ${jobId}: ${res.mergedSha} -> ${res.rollbackSha} (${res.diffStat || 'ok'})\n`,
  );
}

async function handleDiscard(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs discard <job>');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);

  const paths = jobPaths(projectRoot, jobId);
  const meta = readJobMeta(paths.dir);
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  assertCanManageJob(detected, roster, meta);

  if (meta.status === 'running' || isPidAlive(meta.runnerPid) || isBackendJobAlive(projectRoot, meta)) {
    fail(4, `任务 ${jobId} 仍在运行中，请先 cancel 再 discard`);
  }

  if (meta.role === 'write') {
    const res = discardJob({
      repoDir: resolve(projectRoot, meta.repo || 'repo'),
      worktreeDir: meta.worktree,
      branch: meta.branch,
      jobId: meta.job,
      worktreePort: meta.worktreePort ?? null,
      teardownHook: meta.worktreeTeardown || '',
    });
    if (!res.ok) {
      fail(res.exitCode || 4, res.detail || '丢弃 worktree 失败');
    }
  }

  withJobLock(paths.dir, () => {
    const cur = readJobMeta(paths.dir);
    writeJobMeta(paths.dir, {
      ...cur,
      status: 'discarded',
      discardedAt: new Date().toISOString(),
    });
  });

  process.stdout.write(`discarded ${jobId}\n`);
}

async function handleGc(opts) {
  let days = 7;
  if (opts.days !== undefined) {
    const n = Number(opts.days);
    if (!Number.isFinite(n) || n < 0) {
      fail(2, `--days 必须为非负数字，收到: "${opts.days}"`);
    }
    days = n;
  }

  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);
  const hostHuman = isHostHuman(detected, roster);
  const callerName = detected.name || detected.role;

  const allMetas = listAllJobMetas(projectRoot);
  const scopedMetas = hostHuman
    ? allMetas
    : allMetas.filter((m) => m.parentName === callerName);

  const summary = {
    ok: true,
    deletedJobs: [],
    protectedJobs: [],
    skippedFreshJobs: [],
    prunedWorktrees: [],
    errors: [],
  };

  if (scopedMetas.length === 0) {
    if (hostHuman) {
      const res = gcWorktrees({
        projectRoot,
        repoDir: resolve(projectRoot, 'repo'),
        jobs: [],
        days,
        force: Boolean(opts.force),
      });
      if (!res.ok) fail(res.exitCode || 4, res.detail || 'gc 失败');
      Object.assign(summary, res);
    }
  } else {
    const byRepo = new Map();
    for (const m of scopedMetas) {
      const repoRel = m.repo || 'repo';
      if (!byRepo.has(repoRel)) byRepo.set(repoRel, []);
      byRepo.get(repoRel).push(m);
    }
    for (const [repoRel, jobs] of byRepo.entries()) {
      const res = gcWorktrees({
        projectRoot,
        repoDir: resolve(projectRoot, repoRel),
        jobs,
        days,
        force: Boolean(opts.force),
      });
      if (!res.ok) fail(res.exitCode || 4, res.detail || 'gc 失败');
      summary.deletedJobs.push(...res.deletedJobs);
      summary.protectedJobs.push(...res.protectedJobs);
      summary.skippedFreshJobs.push(...res.skippedFreshJobs);
      summary.prunedWorktrees.push(...res.prunedWorktrees);
      summary.errors.push(...res.errors);
    }
  }

  process.stdout.write(
    `gc 完成：删除 ${summary.deletedJobs.length} 个任务，保护未合并写任务 ${summary.protectedJobs.length} 个，清理孤儿 worktree ${summary.prunedWorktrees.length} 个\n`,
  );
  for (const p of summary.protectedJobs) {
    process.stdout.write(`  [保留] ${p.job} (${p.status}, ${p.reason})\n`);
  }
}

async function handleAttach(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(4, '用法：subcli.mjs attach <job>');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const meta = readJobMeta(jobDirFor(projectRoot, jobId));
  if (!meta) {
    fail(4, `未找到任务 ${jobId}`);
  }
  // 副本任务无 tmux 窗口：直接给出 worktree 路径供调用者进入施工。
  if (isNativeCopyJob(meta)) {
    if (!meta.worktree || !existsSync(meta.worktree)) {
      fail(4, `副本 ${jobId} 的 worktree 不存在（${meta.worktree || '无'}）`);
    }
    process.stdout.write(`worktree ${meta.worktree}\n`);
    return;
  }
  // Stage 134 S1a：herdr 任务只给只读观察指引（hc read / 面板 7320），绝不走 tmux attach。
  if (backendNameOfMeta(meta) === 'herdr') {
    const target = meta.herdrAddress || meta.herdrName || jobId;
    process.stdout.write(`herdr: 只读观察 hc read ${target}，或在面板 7320 只读查看（终端 ${target}）\n`);
    return;
  }
  const coords = resolveJobTmuxMeta(projectRoot, meta);
  let cmd = `tmux -L ${coords.socket} attach -r -t ${coords.session}`;
  if (coords.window) cmd += ` \\; select-window -t ${coords.session}:${coords.window}`;
  if (coords.paneId) cmd += ` \\; select-pane -t ${coords.paneId}`;
  process.stdout.write(`${cmd}\n`);
}

async function handleReap(opts) {
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const res = reapSubcliJobs(projectRoot);
  if (opts.json) {
    process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
    return;
  }
  process.stdout.write(`reaped ${res.reaped.length} job(s)\n`);
  for (const r of res.reaped) {
    process.stdout.write(`  ${r.job} -> ${r.reason} (notify=${r.notify}${r.mailId ? ` ${r.mailId}` : ''})\n`);
  }
}

/**
 * D5 开工记录登记：`kickoff --stage <NNN> --to <名字> [--id C###]`，仅 leader 或宿主机 human。
 * 同阶段多次登记合并 members；阶段不同则整份换新。
 */
async function handleKickoff(opts) {
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);
  const callerName = detected.name || detected.role;
  if (!(isHostHuman(detected, roster) || detected.position === 'leader')) {
    fail(2, `越权：仅 leader 或宿主机 human 可登记开工，当前调用者为 ${callerName}`);
  }

  const stageArg = String(opts.stage ?? '').trim();
  if (!/^\d{3}$/.test(stageArg)) {
    fail(2, `--stage 必须为三位阶段编号，收到: "${opts.stage ?? ''}"`);
  }
  const dirs = listStageDirs(projectRoot);
  const active = dirs.length > 0 ? dirs[dirs.length - 1] : null;
  if (!active) {
    fail(3, 'work/stages/ 下没有任何阶段目录，无法登记开工');
  }
  const matched = dirs.filter((d) => d.num === Number(stageArg));
  if (matched.length === 0) {
    fail(3, `未找到阶段目录 work/stages/${stageArg}-*`);
  }
  if (!matched.some((d) => d.dirName === active.dirName)) {
    fail(3, `--stage ${stageArg} 不是当前活跃阶段（编号最大为 ${String(active.num).padStart(3, '0')}：${active.dirName}）`);
  }

  const to = String(opts.to ?? '').trim();
  if (!to) fail(2, '缺少必填参数 --to <名字>');
  const target = roster.members.find((m) => (m.name || m.role) === to) || null;
  if (!target) fail(3, `roster 无此成员 "${to}"`);
  if (target.position !== 'supervisor') {
    fail(2, `--to "${to}" 的职位为 ${target.position}，仅 supervisor 可登记开工`);
  }

  let id = null;
  if (opts.id !== undefined) {
    id = String(opts.id).trim();
    if (!/^C\d{3}$/.test(id)) {
      fail(2, `--id 必须形如 C###，收到: "${id}"`);
    }
  }

  const prev = readKickoffRecord(projectRoot);
  const baseMembers = prev && prev.stage === active.dirName ? prev.members : {};
  const members = { ...baseMembers, [to]: { at: new Date().toISOString(), by: callerName, id } };
  try {
    writeKickoffRecord(projectRoot, { stage: active.dirName, members });
  } catch (err) {
    fail(3, `写开工记录失败: ${err?.message || err}`);
  }
  process.stdout.write(`kickoff ${active.dirName} → ${to}${id ? ` (${id})` : ''}\n`);
}

/**
 * D5 只开副本：`worktree --title <标题> [--repo <相对路径>] [--allow-dirty-base]`。
 * 只建任务目录与 worktree（同 createWorktree，分支 subcli/<job>、播种规则不变），不起 runner / tmux 窗口、
 * 不改父席位状态文件；由调用者自己的引擎子代理在副本内施工，之后 merge / discard。
 * 仅宿主机 human 或 canSpawn=false（引擎自带子代理，如 pi）的席位可用。
 */
async function handleWorktree(opts) {
  const title = String(opts.title ?? '').trim();
  if (!title) fail(2, '缺少必填参数 --title <标题>');

  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);
  const hostHuman = isHostHuman(detected, roster);
  const callerName = detected.name || detected.role;
  const callerMember = hostHuman
    ? null
    : (roster.members.find((m) => (m.name || m.role) === callerName) || null);

  if (!hostHuman && canSpawnSubcli(callerMember?.engine)) {
    fail(
      2,
      `席位 "${callerName}" 的引擎（${callerMember?.engine || '未知'}）支持派发 subcli，请用 spawn；` +
      'worktree 只用于引擎自带子代理的席位',
    );
  }

  // 088 S12（D5）：副本任务与写任务同一纪律——先过开工审读闸门（未登记退 6）。
  requireKickoffGate(projectRoot, roster, detected, 'write');

  const openWrites = listAllJobMetas(projectRoot).filter((m) => (
    m.role === 'write'
    && m.status !== 'merged'
    && m.status !== 'discarded'
    && m.status !== 'rolled_back'
    && Boolean(m.worktree)
    && existsSync(m.worktree)
  ));
  const maxWrite = Number(roster.subcliConfig?.maxWrite) || 3;
  if (openWrites.length >= maxWrite) {
    fail(
      5,
      `达到写任务并发上限 (${openWrites.length}/${maxWrite})，未收口写任务：${describeOpenWriteJobs(openWrites)}。` +
      '请先 merge 或 discard 释放名额后再开副本。',
    );
  }

  const repoRel = String(opts.repo ?? 'repo').trim() || 'repo';
  const repoDir = resolve(projectRoot, repoRel);
  if (!existsSync(repoDir)) fail(3, `repo 目录不存在: ${repoRel}`);

  const jobId = generateJobId(projectRoot, callerName);
  const configuredSeeds = roster.subcliConfig?.worktreeSeed;
  const seeds = Array.isArray(configuredSeeds) && configuredSeeds.length > 0 ? configuredSeeds : 'auto';
  let worktreePort = null;
  try {
    worktreePort = await allocateFreePort();
  } catch (err) {
    fail(4, `分配 codinghub worktree 端口失败: ${err?.message || err}`);
  }
  const wtRes = createWorktree({
    projectRoot,
    repoDir,
    jobId,
    allowDirtyBase: Boolean(opts.allowDirtyBase),
    seeds,
    port: worktreePort,
    setupHook: roster.subcliConfig?.worktreeSetup || '',
  });
  if (!wtRes.ok) {
    fail(wtRes.exitCode || 4, wtRes.detail || '创建 worktree 失败');
  }

  const meta = {
    job: jobId,
    subcli: 'native',
    parentName: callerName,
    parentTerm: (callerMember?.hcTerm && callerMember.hcTerm !== '—') ? callerMember.hcTerm : '—',
    parentNativeId: (callerMember?.nativeId && callerMember.nativeId !== '—') ? callerMember.nativeId : '—',
    cli: 'native',
    model: callerMember?.engine || '—',
    effort: '',
    role: 'write',
    title,
    rust: false,
    rustReason: null,
    cwd: wtRes.worktreeDir,
    repo: repoRel,
    worktree: wtRes.worktreeDir,
    branch: wtRes.branch,
    baseSha: wtRes.baseSha,
    baseBranch: wtRes.baseBranch,
    seededPaths: wtRes.seededPaths,
    dirtyBase: Boolean(wtRes.dirtyBase),
    worktreePort: Number.isInteger(wtRes.worktreePort) && wtRes.worktreePort > 0 ? wtRes.worktreePort : worktreePort,
    worktreeSetup: roster.subcliConfig?.worktreeSetup || null,
    worktreeTeardown: roster.subcliConfig?.worktreeTeardown || null,
    status: 'worktree',
    reason: 'copy',
    attempts: 0,
    maxAttempts: 1,
    timeoutMinutes: null,
    stallMinutes: null,
    verify: null,
    files: [],
    sessionId: null,
    runnerPid: null,
    childPid: null,
    tmuxSocket: null,
    tmuxSession: null,
    tmuxWindow: null,
    tmuxPaneId: null,
    tmuxTarget: null,
    createdAt: new Date().toISOString(),
    startedAt: null,
    endedAt: null,
    notify: 'none',
    mailId: null,
    usage: {
      input: 0,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      totalTokens: 0,
      cost: 0,
    },
    verifyResults: [],
    outOfScopeFiles: [],
    changedFiles: [],
    diffStat: '',
    errorMessage: null,
    resumeMessage: null,
  };

  const taskBody = [
    '---',
    `title: ${JSON.stringify(title)}`,
    'role: write',
    '---',
    '',
    `副本任务：由 \`${callerName}\` 的引擎自带子代理在本 worktree 内施工，无 runner / tmux 窗口。`,
    `完成后由 \`${callerName}\` 执行 \`node scripts/subcli.mjs merge ${jobId}\`（或 discard 丢弃）。`,
    '',
  ].join('\n');

  try {
    initJobDirectory(projectRoot, meta, taskBody);
  } catch (err) {
    try {
      discardJob({
        repoDir,
        worktreeDir: wtRes.worktreeDir,
        branch: wtRes.branch,
        jobId,
        worktreePort: Number.isInteger(wtRes.worktreePort) && wtRes.worktreePort > 0 ? wtRes.worktreePort : worktreePort,
        teardownHook: roster.subcliConfig?.worktreeTeardown || '',
      });
    } catch {
      // ignore rollback failure
    }
    fail(4, `初始化副本任务失败: ${err?.message || err}`);
  }

  if (opts.json) {
    process.stdout.write(`${JSON.stringify({
      job: jobId,
      worktree: wtRes.worktreeDir,
      branch: wtRes.branch,
      baseSha: wtRes.baseSha,
      baseBranch: wtRes.baseBranch,
      worktreePort: wtRes.worktreePort,
    }, null, 2)}\n`);
    return;
  }
  process.stdout.write(`worktree ${jobId}\n${wtRes.worktreeDir}\n`);
}

/**
 * D6 受控转交：`adopt <job> --to <名字>`，仅 leader 或宿主机 human。
 * 只改父级归属与 adoptions 留痕，不动 tmux 窗口 / worktree / 分支 / 尝试次数与打回次数。
 * C153(a) 勘误：无 tmuxWindow 的老任务（084 及更早）先按**原**父级写入窗口名，保证转交后坐标不变。
 */
async function handleAdopt(opts, positional) {
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  const roster = loadRosterOrFail(projectRoot);
  const detected = await resolveCallerOrFail(roster);
  const callerName = detected.name || detected.role;
  if (!(isHostHuman(detected, roster) || detected.position === 'leader')) {
    fail(2, `越权：仅 leader 或宿主机 human 可转交 subcli 任务，当前调用者为 ${callerName}`);
  }

  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs adopt <job> --to <名字>');
  }

  const to = String(opts.to ?? '').trim();
  if (!to) fail(2, '缺少必填参数 --to <名字>');
  if (to === 'human') fail(2, '--to 不能为 human');
  const target = roster.members.find((m) => (m.name || m.role) === to) || null;
  if (!target) fail(3, `roster 无此成员 "${to}"`);
  if (target.position !== 'supervisor' && target.position !== 'leader') {
    fail(2, `--to "${to}" 的职位为 ${target.position}，仅 supervisor 或 leader 可接手`);
  }

  const jobDir = jobPaths(projectRoot, jobId).dir;
  const meta = readJobMeta(jobDir);
  if (!meta) {
    fail(3, `未找到任务 ${jobId}`);
  }
  if (meta.status === 'merged' || meta.status === 'discarded' || meta.status === 'rolled_back') {
    fail(4, `任务 ${jobId} 已终态（${meta.status}），无法转交`);
  }
  const waitLock = readWaitLock(jobDir);
  if (waitLock && isPidAlive(waitLock.pid)) {
    fail(4, `原父级仍在等待（pid ${waitLock.pid}），先让它退出`);
  }

  const parentTerm = (target.hcTerm && target.hcTerm !== '—') ? target.hcTerm : '—';
  const parentNativeId = (target.nativeId && target.nativeId !== '—') ? target.nativeId : '—';

  let patchedWindow = false;
  let fromName = null;
  updateJobMetaLocked(jobDir, (cur) => {
    const from = cur.parentName;
    fromName = from;
    const copy = isNativeCopyJob(cur);
    // 副本任务没有 tmux 坐标：不按父级补写窗口名（写了也不该被探测）。
    const fixed = (copy || cur.tmuxWindow)
      ? cur
      : { ...cur, tmuxWindow: tmuxWindowName(projectRoot, from) };
    patchedWindow = !copy && !cur.tmuxWindow;
    return {
      ...fixed,
      parentName: to,
      parentPosition: String(target.position || '').trim() || 'default',
      network: fixed.network ?? null,
      parentTerm,
      parentNativeId,
      adoptions: [
        ...(Array.isArray(fixed.adoptions) ? fixed.adoptions : []),
        { from, to, by: callerName, at: new Date().toISOString() },
      ],
    };
  });

  process.stdout.write(
    `adopt ${jobId}: ${fromName} → ${to}`
    + `${patchedWindow ? `（已按原父级补写窗口名 ${tmuxWindowName(projectRoot, fromName)}）` : ''}\n`,
  );
}

async function handlePane(opts, positional) {
  const jobId = positional[1];
  if (!jobId || !isValidJobId(jobId)) {
    fail(2, '用法：subcli.mjs _pane <job> [--project-root <dir>]');
  }
  const projectRoot = resolveProjectRootOrFail(opts.projectRoot);
  await runJobPane(projectRoot, jobId, { subcliScriptPath: SELF_PATH });
}

function printHelp() {
  process.stdout.write([
    '用法：node scripts/subcli.mjs <子命令> [选项]',
    '子命令：',
    '  spawn   --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>]',
    '  run     --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>] [--wait <秒>]',
    '  resume  <job> (--message <text> | --message-file <f>)',
    '  status  [<job>] [--all] [--json]',
    '  cancel  <job>',
    '  merge   <job> [--message <m>] [--force]',
    '  rollback <job> [--dry-run] [--message <m>] [--json]',
    '  discard <job>',
    '  gc      [--days 7] [--force]',
    '  attach  <job>',
    '  reap',
    '  kickoff --stage <NNN> --to <名字> [--id C###]',
    '  adopt   <job> --to <名字>',
    '  worktree --title <标题> [--repo <相对路径>] [--allow-dirty-base]',
    '通用选项：--project-root <dir>',
    '',
  ].join('\n'));
}

async function main() {
  const { opts, positional } = parseCliArgs(RAW_ARGS);
  const cmd = positional[0];
  if (opts.help || !cmd) {
    printHelp();
    process.exit(cmd ? 0 : 2);
  }

  switch (cmd) {
    case 'spawn':
    case 'run':
      await handleSpawnOrRun(cmd, opts);
      break;
    case 'resume':
      await handleResume(opts, positional);
      break;
    case 'status':
      await handleStatus(opts, positional);
      break;
    case 'cancel':
      await handleCancel(opts, positional);
      break;
    case 'merge':
      await handleMerge(opts, positional);
      break;
    case 'rollback':
      await handleRollback(opts, positional);
      break;
    case 'discard':
      await handleDiscard(opts, positional);
      break;
    case 'gc':
      await handleGc(opts);
      break;
    case 'attach':
      await handleAttach(opts, positional);
      break;
    case 'reap':
      await handleReap(opts);
      break;
    case 'kickoff':
      await handleKickoff(opts);
      break;
    case 'adopt':
      await handleAdopt(opts, positional);
      break;
    case 'worktree':
      await handleWorktree(opts);
      break;
    case '_pane':
      await handlePane(opts, positional);
      break;
    default:
      fail(2, `未知子命令 "${cmd}"`);
  }
}

if (IS_MAIN) await main();
