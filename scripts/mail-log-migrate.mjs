#!/usr/bin/env node
// 旧 mail.log → 分卷日志迁移（084 S8 / D-026 / AT10）
//
// 旧格式：`<ISO 时间>\t<from>\t<to>\t<id>\t<事件>\t<原因码>`（6 列，单文件 work/mail/<role>/mail.log）。
// 新格式：work/mail/<role>/log/<起>-<止>.log（默认每卷 500 条，首列递增 seq）+ log/INDEX.md。
//
// 合并规则（D-026 / probes/d026-log-review report §A5）：
//   · 按信件 ID 归组，不按物理相邻判断；同一 ID 的 hold 段内 reason 相同且中间没有该信的其它
//     非 hold 事件才算同一连续段（别的信件的行夹在中间不打断）。
//   · 同一段 ≥ 2 行才合并；1 行原样保留。
//   · 摘要行放在段首行位置，保留首行时间 / from / to / id / hold / reason，第 8 列写
//     `merged count=<N> first=<首行时间> last=<末行时间>`。
//   · 绝不编造 dead/deleted 终态行；无终态信件在结果与控制台列出。
//   · 行数守恒 + 按信件 ID 逐封计数守恒；失败中止且不覆盖目标。
//   · 原文件备份到 ledger/archive/YYYY-MM-DD-<role>-mail.log（同日同内容幂等复用，不同内容加序号）；
//     目标写成功并校验后才删除旧 mail.log。
//
// CLI：
//   node scripts/mail-log-migrate.mjs --project-root <dir> [--role <role>] [--dry-run]

import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  mailLogDir,
  mailLogVolumeSize,
  readMailLogEntries,
  rebuildMailLogIndex,
} from './mail.mjs';
import { findProjectRoot } from './roster.mjs';

export const OLD_MAIL_LOG_NAME = 'mail.log';
export const DEFAULT_TERMINAL_EVENTS = Object.freeze(['read', 'dead', 'recalled', 'superseded', 'expired', 'delivered']);

const logSafe = (v) => String(v ?? '').replace(/[\t\r\n]+/g, ' ').trim();
const pad = (n) => String(n).padStart(6, '0');
const volumeName = (start, end) => `${pad(start)}-${pad(end)}.log`;

function parseOldLine(raw) {
  const cols = String(raw).split('\t');
  if (cols.length < 6) return null;
  return { ts: cols[0] ?? '', from: cols[1] ?? '', to: cols[2] ?? '', id: cols[3] ?? '', event: cols[4] ?? '', reason: cols[5] ?? '', raw };
}

function perLetterStats(rows, logical) {
  const out = new Map();
  for (const row of rows) {
    if (!row.id) continue;
    const cur = out.get(row.id) ?? { original: 0, output: 0, logical: 0 };
    if (logical) cur.logical += 1;
    else cur.original += 1;
    out.set(row.id, cur);
  }
  return out;
}

/**
 * 纯函数：把旧 6 列行数组按 D-026 规则归并。
 * 返回 { lines, originalCount, outputCount, logicalOutputCount, mergedSegments,
 *        invalidLines, missingTerminalIds, perLetter }。
 * lines 元素为迁移后的逻辑记录（extra 为第 8 列；mergedCount 仅摘要行非空）。
 */
export function mergeOldMailLogLines(lines, { terminalEvents = DEFAULT_TERMINAL_EVENTS } = {}) {
  const terminal = new Set(terminalEvents);
  const parsed = [];
  const invalidLines = [];
  for (const raw of Array.isArray(lines) ? lines : []) {
    if (String(raw ?? '').length === 0) continue;
    const entry = parseOldLine(raw);
    if (!entry) { invalidLines.push(String(raw)); continue; }
    parsed.push(entry);
  }

  // 按信件 ID 独立维护当前 hold 段；别的信件的行不打断。
  const segments = [];
  const active = new Map();
  for (let i = 0; i < parsed.length; i += 1) {
    const entry = parsed[i];
    if (!entry.id) continue;
    const seg = active.get(entry.id);
    if (entry.event === 'hold') {
      if (seg && seg.reason === entry.reason) {
        seg.count += 1;
        seg.endIndex = i;
        seg.lastTs = entry.ts;
        seg.indexes.push(i);
      } else {
        const next = { id: entry.id, reason: entry.reason, count: 1, startIndex: i, endIndex: i, firstTs: entry.ts, lastTs: entry.ts, indexes: [i] };
        active.set(entry.id, next);
        segments.push(next);
      }
    } else if (seg) {
      // 该信任何非 hold 事件都终结当前段；之后同因 hold 必须重新记。
      active.delete(entry.id);
    }
  }

  const mergedSegments = segments.filter((s) => s.count >= 2);
  const summaryAt = new Map(mergedSegments.map((s) => [s.startIndex, s]));
  const skip = new Set();
  for (const s of mergedSegments) {
    for (const i of s.indexes) if (i !== s.startIndex) skip.add(i);
  }

  const out = [];
  for (let i = 0; i < parsed.length; i += 1) {
    if (skip.has(i)) continue;
    const entry = parsed[i];
    const summary = summaryAt.get(i);
    if (summary) {
      out.push({
        ts: entry.ts,
        from: entry.from,
        to: entry.to,
        id: entry.id,
        event: 'hold',
        reason: entry.reason,
        extra: `merged count=${summary.count} first=${summary.firstTs} last=${summary.lastTs}`,
        mergedCount: summary.count,
      });
    } else {
      out.push({ ...entry, extra: '', mergedCount: null });
    }
  }

  const originalPer = perLetterStats(parsed, false);
  const logicalPer = new Map();
  for (const row of out) {
    if (!row.id) continue;
    const cur = logicalPer.get(row.id) ?? 0;
    logicalPer.set(row.id, cur + (row.mergedCount ?? 1));
  }
  const perLetter = new Map();
  for (const [id, st] of originalPer) perLetter.set(id, { original: st.original, output: logicalPer.get(id) ?? 0 });
  for (const [id, n] of logicalPer) if (!perLetter.has(id)) perLetter.set(id, { original: 0, output: n });

  const terminalIds = new Set();
  for (const entry of parsed) if (entry.id && terminal.has(entry.event)) terminalIds.add(entry.id);
  const allIds = new Set(parsed.map((e) => e.id).filter(Boolean));
  const missingTerminalIds = [...allIds].filter((id) => !terminalIds.has(id)).sort();

  const logicalOutputCount = out.reduce((n, row) => n + (row.mergedCount ?? 1), 0);
  return {
    lines: out,
    originalCount: parsed.length,
    outputCount: out.length,
    logicalOutputCount,
    mergedSegments,
    invalidLines,
    missingTerminalIds,
    perLetter,
  };
}

function atomicWrite(file, text, mode = 0o644) {
  mkdirSync(dirname(file), { recursive: true });
  const tmp = join(dirname(file), `.${basename(file)}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  writeFileSync(tmp, text, { encoding: 'utf8', mode });
  try { renameSync(tmp, file); } catch (e) { try { unlinkSync(tmp); } catch { /* ignore */ } throw e; }
}

function listRolesWithOldLog(root) {
  const base = join(root, 'work', 'mail');
  let entries = [];
  try { entries = readdirSync(base, { withFileTypes: true }); } catch { return []; }
  return entries
    .filter((e) => e.isDirectory() && existsSync(join(base, e.name, OLD_MAIL_LOG_NAME)))
    .map((e) => e.name)
    .sort();
}

function sameFileContent(path, text) {
  try { return readFileSync(path, 'utf8') === text; } catch { return false; }
}

function pickBackupPath(root, role, oldText, nowMs) {
  const archiveDir = join(root, 'ledger', 'archive');
  const date = new Date(nowMs).toISOString().slice(0, 10);
  const base = join(archiveDir, `${date}-${role}-mail.log`);
  if (!existsSync(base)) return { path: base, reused: false };
  if (sameFileContent(base, oldText)) return { path: base, reused: true };
  for (let n = 2; ; n += 1) {
    const cand = `${base}.${n}`;
    if (!existsSync(cand)) return { path: cand, reused: false };
    if (sameFileContent(cand, oldText)) return { path: cand, reused: true };
  }
}

function verifyTarget(root, role, expected) {
  const entries = readMailLogEntries(root, role);
  if (entries.length !== expected.outputCount) {
    throw new Error(`迁移后行数不符：期望 ${expected.outputCount}，实得 ${entries.length}`);
  }
  let logical = 0;
  for (let i = 0; i < entries.length; i += 1) {
    if (entries[i].seq !== i + 1) throw new Error(`迁移后序号不连续：第 ${i + 1} 行 seq=${entries[i].seq}`);
    const m = /^merged count=(\d+) first=(\S+) last=(\S+)$/.exec(entries[i].extra || '');
    logical += m ? Number(m[1]) : 1;
  }
  if (logical !== expected.logicalOutputCount) {
    throw new Error(`迁移后逻辑行数不符：期望 ${expected.logicalOutputCount}，实得 ${logical}`);
  }
}

/**
 * 迁移单个角色。返回 { ok, role, ... }；幂等：旧 mail.log 已不存在且目标日志已存在 → skipped:'already_migrated'。
 * 失败绝不删除旧 mail.log，也绝不覆盖已有目标分卷。
 */
export function migrateMailLog(root, role, opts = {}) {
  const dryRun = Boolean(opts.dryRun);
  const nowMs = Number.isFinite(Number(opts.now)) ? Number(opts.now) : Date.now();
  const oldFile = join(root, 'work', 'mail', role, OLD_MAIL_LOG_NAME);
  const logDir = mailLogDir(root, role);
  const indexFile = join(logDir, 'INDEX.md');
  const volumeSize = Number.isInteger(Number(opts.volumeSize)) && Number(opts.volumeSize) > 0
    ? Number(opts.volumeSize)
    : mailLogVolumeSize();

  if (!existsSync(oldFile)) {
    const hasTarget = existsSync(indexFile) || readMailLogEntries(root, role).length > 0;
    return {
      ok: true,
      role,
      skipped: hasTarget ? 'already_migrated' : 'no_old_log',
      dryRun,
    };
  }

  const oldText = readFileSync(oldFile, 'utf8');
  const merged = mergeOldMailLogLines(oldText.split('\n'), opts.terminalEvents ? { terminalEvents: opts.terminalEvents } : {});
  if (merged.invalidLines.length > 0) {
    return { ok: false, role, error: 'invalid_lines', invalidLines: merged.invalidLines.slice(0, 5), invalidCount: merged.invalidLines.length };
  }
  if (merged.logicalOutputCount !== merged.originalCount) {
    return { ok: false, role, error: 'line_count_mismatch', original: merged.originalCount, logicalOutput: merged.logicalOutputCount };
  }
  for (const [id, st] of merged.perLetter) {
    if (st.original !== st.output) {
      return { ok: false, role, error: 'per_letter_count_mismatch', id, original: st.original, output: st.output };
    }
  }

  const targetAlreadyExists = existsSync(indexFile) || readMailLogEntries(root, role).length > 0;
  if (targetAlreadyExists) {
    return { ok: false, role, error: 'target_exists' }; // 崩溃半迁移：保留旧文件交人工核查，绝不覆盖/重复追加
  }

  const backup = pickBackupPath(root, role, oldText, nowMs);
  const stats = {
    originalLines: merged.originalCount,
    outputLines: merged.outputCount,
    logicalLines: merged.logicalOutputCount,
    mergedSegments: merged.mergedSegments.length,
    mergedRowsRemoved: merged.originalCount - merged.outputCount,
    missingTerminalIds: merged.missingTerminalIds,
    volumeSize,
  };
  if (dryRun) {
    return { ok: true, role, dryRun: true, wouldMerge: true, backupPath: backup.path, ...stats };
  }

  // 1) 备份旧文件（同日同内容幂等复用；不同内容加序号，绝不覆盖旧备份）。
  if (!backup.reused) atomicWrite(backup.path, oldText, 0o600);

  // 2) 按迁移后的逻辑记录写分卷（每卷 volumeSize 条，首列 seq 从 1 连续递增）。
  mkdirSync(logDir, { recursive: true });
  const volumes = new Map();
  let seq = 0;
  for (const row of merged.lines) {
    seq += 1;
    const start = Math.floor((seq - 1) / volumeSize) * volumeSize + 1;
    const end = start + volumeSize - 1;
    const name = volumeName(start, end);
    if (!volumes.has(name)) volumes.set(name, []);
    const fields = [seq, row.ts, row.from, row.to, row.id, row.event, row.reason];
    if (row.extra !== '' && row.extra != null) fields.push(logSafe(row.extra));
    volumes.get(name).push(fields.join('\t'));
  }

  try {
    for (const [name, rows] of volumes) atomicWrite(join(logDir, name), `${rows.join('\n')}\n`);
    // 3) 重建 INDEX.md / 索引状态 / letter-state，再做行数与序号守恒校验（失败保留旧文件并清理本次新建目标）。
    rebuildMailLogIndex(root, role);
    verifyTarget(root, role, merged);
  } catch (e) {
    for (const name of volumes.keys()) { try { unlinkSync(join(logDir, name)); } catch { /* ignore */ } }
    for (const f of ['INDEX.md', '.mail-log-index.json', '.letter-state.json']) { try { unlinkSync(join(logDir, f)); } catch { /* ignore */ } }
    return { ok: false, role, error: 'verify_failed', detail: String(e?.message ?? e) };
  }

  // 4) 校验通过后才清理旧单文件；迁移后 appendMailLog 会从磁盘最大卷顺延。
  unlinkSync(oldFile);

  return {
    ok: true,
    role,
    migrated: true,
    backupPath: backup.path,
    backupReused: backup.reused,
    volumes: [...volumes.keys()],
    ...stats,
  };
}

function parseArgs(argv) {
  const opts = { projectRoot: null, role: null, dryRun: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--project-root') { opts.projectRoot = argv[++i] ?? null; continue; }
    if (a === '--role') { opts.role = argv[++i] ?? null; continue; }
    if (a === '--dry-run') { opts.dryRun = true; continue; }
    if (a === '--help' || a === '-h') { opts.help = true; continue; }
    throw new Error(`未知参数：${a}`);
  }
  return opts;
}

const IS_CLI = (() => {
  try { return Boolean(process.argv[1]) && fileURLToPath(import.meta.url) === process.argv[1]; } catch { return false; }
})();

if (IS_CLI) {
  let opts;
  try { opts = parseArgs(process.argv.slice(2)); } catch (e) { console.error(`✗ ${e.message}`); process.exit(2); }
  if (opts.help) {
    console.log('用法：node scripts/mail-log-migrate.mjs --project-root <dir> [--role <role>] [--dry-run]');
    process.exit(0);
  }
  const root = findProjectRoot(opts.projectRoot);
  if (!root) { console.error('✗ 未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）'); process.exit(2); }
  const roles = opts.role ? [opts.role] : listRolesWithOldLog(root);
  if (roles.length === 0) {
    console.log('（无旧 mail.log 需要迁移）');
    process.exit(0);
  }
  let failed = false;
  for (const role of roles) {
    const r = migrateMailLog(root, role, { dryRun: opts.dryRun });
    if (!r.ok) {
      failed = true;
      console.error(`✗ ${role}: ${r.error}${r.id ? `（${r.id}）` : ''}`);
      continue;
    }
    if (r.skipped) {
      console.log(`- ${role}: 跳过（${r.skipped}）`);
      continue;
    }
    const verb = r.dryRun ? '将迁移' : '已迁移';
    console.log(`✓ ${role}: ${verb} ${r.originalLines} 行 → ${r.outputLines} 行（${r.mergedSegments} 段合并，${r.volumes ? r.volumes.join(', ') : `${r.volumeSize} 条/卷`}）`);
    console.log(`  备份：${r.backupPath}${r.backupReused ? '（同内容复用）' : ''}`);
    if (r.missingTerminalIds?.length) console.log(`  无终态信件：${r.missingTerminalIds.join(', ')}`);
    if (r.dryRun) console.log('  （干跑：未写盘、未删除旧 mail.log）');
  }
  process.exit(failed ? 1 : 0);
}
