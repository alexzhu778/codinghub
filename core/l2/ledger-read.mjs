// L2 台账只读查询库（阶段 105 S1 / T470）。
//
// 与 scripts/read.mjs 的读取、截取与选择器语义保持逐字等价；只做纯同步文件读取，
// 仅依赖 Node 内建模块，不创建子进程、不写盘、不终止宿主进程。
//
// 用法：
//   readLedgerDocument(projectRoot, { category: 'tasks' })
//   readLedgerDocument(projectRoot, { category: 'log', latest: 3 })
//   readLedgerDocument(projectRoot, { category: 'decisions', selector: 'D-002' })
//
// 返回 { projectRoot, category, file, selector, latest, output }。

import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

/** 九类台账（顺序即对外展示顺序）。 */
export const LEDGER_CATEGORIES = Object.freeze([
  'tasks',
  'log',
  'decisions',
  'gotchas',
  'issues',
  'params',
  'experiments',
  'research',
  'roster',
]);

const LEDGER_FILES = Object.freeze({
  tasks: 'ledger/tasks.md',
  log: 'ledger/log.md',
  decisions: 'ledger/decisions.md',
  gotchas: 'ledger/gotchas.md',
  issues: 'ledger/issues.md',
  params: 'ledger/params.md',
  experiments: 'ledger/experiments.md',
  research: 'ledger/research.md',
  roster: 'ledger/roster.md',
});

function codedError(code, message, exitCode = 1) {
  const error = new Error(String(message ?? code ?? '台账读取错误'));
  error.name = 'LedgerReadError';
  error.code = String(code);
  error.exitCode = Number.isInteger(Number(exitCode)) ? Number(exitCode) : 1;
  return error;
}

function invalidParams(message) {
  return codedError('INVALID_PARAMS', message, 2);
}

function noMatch(message) {
  return codedError('NO_MATCH', message, 4);
}

function normalizeProjectRoot(projectRoot) {
  const raw = typeof projectRoot === 'string' ? projectRoot.trim() : '';
  if (!raw) throw invalidParams('readLedgerDocument 需要非空 projectRoot');
  return resolve(raw);
}

function normalizeCategory(category) {
  const text = typeof category === 'string' ? category.trim() : '';
  if (!text || !Object.hasOwn(LEDGER_FILES, text)) {
    throw invalidParams(
      '用法: readLedgerDocument(projectRoot, { category: <tasks|log|decisions|gotchas|issues|params|experiments|research|roster>, selector?, latest? })',
    );
  }
  return text;
}

function normalizeLatest(latest) {
  if (latest === null || latest === undefined) return null;
  if (typeof latest !== 'number' || !Number.isInteger(latest) || latest <= 0) {
    throw invalidParams('latest 必须为正整数');
  }
  return latest;
}

function normalizeSelector(selector) {
  if (selector === null || selector === undefined) return null;
  if (typeof selector !== 'string' && typeof selector !== 'number' && typeof selector !== 'bigint') {
    throw invalidParams('selector 必须是字符串');
  }
  const text = String(selector).trim();
  return text === '' ? null : text;
}

/** 与 scripts/read.mjs 完全一致的表格数据行判定。 */
function isTableDataRow(line) {
  return /^\|/.test(line)
    && !/^\|[\s:-]*\|/.test(line)
    && !/^\| *(编号|文件|职位|类别|找它)/.test(line);
}

/**
 * 读取台账文档。
 * - 非法类目 / latest 非正整数 / latest 与 selector 互斥冲突 → INVALID_PARAMS（exit 2）；
 * - 台账文件缺失或选择器无命中 → NO_MATCH（exit 4）。
 */
export function readLedgerDocument(projectRoot, options = {}) {
  const source = options && typeof options === 'object' && !Array.isArray(options) ? options : {};
  const { category, selector = null, latest = null } = source;
  const root = normalizeProjectRoot(projectRoot);
  const safeCategory = normalizeCategory(category);
  const safeLatest = normalizeLatest(latest);
  const safeSelector = normalizeSelector(selector);

  if (safeLatest !== null && safeSelector !== null) {
    throw invalidParams('latest 与 selector 不能同时使用');
  }

  const file = LEDGER_FILES[safeCategory];
  const filePath = join(root, ...file.split('/'));

  let text;
  try {
    text = readFileSync(filePath, 'utf8');
  } catch (error) {
    if (error && (error.code === 'ENOENT' || error.code === 'ENOTDIR')) {
      throw noMatch(`台账文件不存在：${file}`);
    }
    throw codedError('INTERNAL_ERROR', `读取台账文件失败：${file}（${error?.message ?? error}）`, 1);
  }

  const lines = text.split('\n');
  let output;

  if (safeLatest !== null) {
    const rows = lines.filter(isTableDataRow);
    const header = lines.filter((line) => /^\|/.test(line)).slice(0, 2);
    output = [...header, ...rows.slice(-safeLatest)].join('\n');
    return {
      projectRoot: root,
      category: safeCategory,
      file,
      selector: null,
      latest: safeLatest,
      output,
    };
  }

  if (!safeSelector) {
    output = lines.join('\n');
    return {
      projectRoot: root,
      category: safeCategory,
      file,
      selector: null,
      latest: null,
      output,
    };
  }

  const sel = safeSelector.toUpperCase();

  // ## 节台账（decisions / gotchas / research / experiments 等）：打印整节。
  const headIdx = lines.findIndex((line) => /^##\s/.test(line) && line.toUpperCase().includes(sel));
  if (headIdx !== -1) {
    let end = lines.length;
    for (let i = headIdx + 1; i < lines.length; i += 1) {
      if (/^##\s/.test(lines[i])) {
        end = i;
        break;
      }
    }
    output = lines.slice(headIdx, end).join('\n');
    return {
      projectRoot: root,
      category: safeCategory,
      file,
      selector: sel,
      latest: null,
      output,
    };
  }

  // 表格台账：打印命中行；兼容原样大写匹配与大小写不敏感匹配。
  const hits = lines.filter((line) => {
    if (line.startsWith(`| ${sel}`) || line.includes(` ${sel} `)) return true;
    const upper = line.toUpperCase();
    return upper.startsWith(`| ${sel}`) || upper.includes(` ${sel} `);
  });

  if (hits.length === 0) {
    throw noMatch(`无命中：${safeCategory} 里找不到 "${safeSelector}"`);
  }

  return {
    projectRoot: root,
    category: safeCategory,
    file,
    selector: sel,
    latest: null,
    output: hits.join('\n'),
  };
}
