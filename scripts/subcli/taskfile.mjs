// Stage 083 S5 (D5): 任务单 Markdown + 简单 YAML 头部解析、路径/范围校验与首条消息组装

import { existsSync, readFileSync } from 'node:fs';
import { isAbsolute, join, relative, resolve } from 'node:path';

const ALLOWED_KEYS = new Set(['title', 'role', 'cwd', 'repo', 'timeout', 'verify', 'files', 'rust', 'network']);
const LIST_ONLY_KEYS = new Set(['verify', 'files']);
const SCALAR_ONLY_KEYS = new Set(['title', 'role', 'cwd', 'repo', 'timeout', 'rust', 'network']);

/**
 * 剥离未被引号包裹的 YAML 行尾注释（# ...）。
 * 保留引号内部或紧贴非空白字符的 '#'（如 verify 命令或 URL 片段）。
 */
function stripInlineComment(raw) {
  let quote = null;
  let escaped = false;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (quote === "'") {
      if (ch === "'") quote = null;
      continue;
    }
    if (quote === '"') {
      if (ch === '\\') {
        escaped = true;
      } else if (ch === '"') {
        quote = null;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      continue;
    }
    if (ch === '#' && (i === 0 || /\s/.test(raw[i - 1]))) {
      return raw.slice(0, i).trimEnd();
    }
  }
  return raw.trimEnd();
}

function unquoteYamlScalar(raw) {
  const s = String(raw ?? '').trim();
  if (s.length >= 2) {
    if ((s.startsWith('"') && s.endsWith('"')) || (s.startsWith("'") && s.endsWith("'"))) {
      const inner = s.slice(1, -1);
      if (s.startsWith('"')) {
        return inner
          .replace(/\\n/g, '\n')
          .replace(/\\t/g, '\t')
          .replace(/\\"/g, '"')
          .replace(/\\\\/g, '\\');
      }
      return inner.replace(/''/g, "'");
    }
  }
  return s;
}

function parseFrontmatterYaml(yamlText) {
  const lines = String(yamlText ?? '').split(/\r?\n/);
  const data = {};
  let currentListKey = null;

  for (let i = 0; i < lines.length; i += 1) {
    const lineNo = i + 1;
    const rawLine = lines[i];
    const cleanLine = stripInlineComment(rawLine);
    if (!cleanLine.trim()) continue;

    // 列表项：`- item`（允许前导空格）
    const listMatch = /^[ \t]*-[ \t]*(.*)$/.exec(cleanLine);
    if (listMatch) {
      if (!currentListKey) {
        throw new Error(`YAML 第 ${lineNo} 行：孤立列表项 "${cleanLine.trim()}"`);
      }
      const itemVal = unquoteYamlScalar(listMatch[1]);
      if (!itemVal) {
        throw new Error(`YAML 第 ${lineNo} 行：列表项不能为空`);
      }
      if (!Array.isArray(data[currentListKey])) data[currentListKey] = [];
      data[currentListKey].push(itemVal);
      continue;
    }

    // 不支持任意缩进嵌套映射
    if (/^[ \t]+/.test(cleanLine)) {
      throw new Error(`YAML 第 ${lineNo} 行：不支持嵌套缩进语法 "${cleanLine.trim()}"`);
    }

    const kvMatch = /^([A-Za-z_][A-Za-z0-9_-]*):(.*)$/.exec(cleanLine);
    if (!kvMatch) {
      throw new Error(`YAML 第 ${lineNo} 行：无法解析 "${cleanLine.trim()}"`);
    }

    const key = kvMatch[1];
    const rest = kvMatch[2];
    if (!ALLOWED_KEYS.has(key)) {
      throw new Error(`YAML 第 ${lineNo} 行：不支持的字段 "${key}"`);
    }
    if (rest.length > 0 && !/^\s/.test(rest)) {
      throw new Error(`YAML 第 ${lineNo} 行：键 "${key}:" 后须有空白或换行`);
    }
    if (Object.prototype.hasOwnProperty.call(data, key)) {
      throw new Error(`YAML 第 ${lineNo} 行：重复字段 "${key}"`);
    }

    const valTrim = rest.trim();
    if (!valTrim) {
      if (SCALAR_ONLY_KEYS.has(key)) {
        data[key] = '';
        currentListKey = null;
      } else {
        data[key] = [];
        currentListKey = key;
      }
      continue;
    }

    currentListKey = null;
    if (valTrim === '[]') {
      if (!LIST_ONLY_KEYS.has(key)) {
        throw new Error(`YAML 第 ${lineNo} 行：标量字段 "${key}" 不支持列表值 []`);
      }
      data[key] = [];
      continue;
    }
    if (valTrim.startsWith('{') || valTrim.startsWith('[')) {
      throw new Error(`YAML 第 ${lineNo} 行：不支持内联集合语法 "${valTrim}"`);
    }

    const scalar = unquoteYamlScalar(valTrim);
    if (key === 'files') {
      data[key] = [scalar];
    } else if (key === 'verify') {
      data[key] = [scalar];
    } else {
      data[key] = scalar;
    }
  }

  return data;
}

function normalizeSafeRelPath(raw, fieldName, projectRoot) {
  const s = String(raw ?? '').trim();
  if (!s) {
    throw new Error(`字段 ${fieldName} 不能为空`);
  }
  if (s.includes('\0') || isAbsolute(s)) {
    throw new Error(`字段 ${fieldName} 必须为相对项目根的路径: ${s}`);
  }
  const resolvedRoot = resolve(projectRoot);
  const resolvedTarget = resolve(resolvedRoot, s);
  const rel = relative(resolvedRoot, resolvedTarget);
  if (rel === '..' || rel.startsWith(`..${'/'}`) || rel.startsWith('..\\') || isAbsolute(rel)) {
    throw new Error(`字段 ${fieldName} 越出项目根: ${s}`);
  }
  return rel === '' ? '.' : rel.replace(/\\/g, '/');
}

export function parseTaskMarkdown(rawText, {
  projectRoot,
  roleOverride = null,
  defaultTimeoutMinutes = 60,
} = {}) {
  const text = String(rawText ?? '');
  const m = /^(?:\uFEFF)?---[ \t]*\r?\n([\s\S]*?)\r?\n---[ \t]*(?:\r?\n|$)([\s\S]*)$/.exec(text);
  if (!m) {
    throw new Error('任务单缺少合法 YAML 头部（须以 --- 开头并以 --- 结束）');
  }

  const fields = parseFrontmatterYaml(m[1]);
  const body = m[2].replace(/^(?:\r?\n)+/, '').trimEnd();

  // title: 必填，非空 ≤ 80 字
  const title = typeof fields.title === 'string' ? fields.title.trim() : '';
  if (!title) {
    throw new Error('任务单缺少必填字段 title');
  }
  if ([...title].length > 80) {
    throw new Error(`任务单 title 超过 80 字上限（当前 ${[...title].length} 字）`);
  }

  // role: read | write（可由命令行 --role 覆盖）
  if (fields.role !== undefined && fields.role !== 'read' && fields.role !== 'write') {
    throw new Error(`任务单 role 必须为 read 或 write，收到: "${fields.role}"`);
  }
  let role = fields.role || null;
  if (roleOverride !== null && roleOverride !== undefined && roleOverride !== '') {
    if (roleOverride !== 'read' && roleOverride !== 'write') {
      throw new Error(`命令行 --role 必须为 read 或 write，收到: "${roleOverride}"`);
    }
    role = roleOverride;
  }
  if (role !== 'read' && role !== 'write') {
    throw new Error('任务单缺少 role（须为 read 或 write）');
  }

  // timeout: 分钟，1–240，缺省取 roster subcliConfig.timeoutMinutes（60）
  let timeoutMinutes = Number(defaultTimeoutMinutes) || 60;
  if (fields.timeout !== undefined && fields.timeout !== '') {
    if (!/^\d+$/.test(String(fields.timeout))) {
      throw new Error(`任务单 timeout 必须为 1–240 之间的整数（分钟），收到: "${fields.timeout}"`);
    }
    const n = Number(fields.timeout);
    if (!Number.isInteger(n) || n < 1 || n > 240) {
      throw new Error(`任务单 timeout 超出范围 1–240（分钟），收到: ${n}`);
    }
    timeoutMinutes = n;
  }

  // repo: write 任务的 git 仓库目录（相对项目根，默认 repo）
  const rawRepo = fields.repo !== undefined && fields.repo !== '' ? fields.repo : 'repo';
  const repoRel = projectRoot ? normalizeSafeRelPath(rawRepo, 'repo', projectRoot) : String(rawRepo).trim();

  // cwd: 相对项目根（read 默认 repo；write 固定为 worktree 根）
  const rawCwd = fields.cwd !== undefined && fields.cwd !== '' ? fields.cwd : 'repo';
  const cwdRel = projectRoot ? normalizeSafeRelPath(rawCwd, 'cwd', projectRoot) : String(rawCwd).trim();
  if (role === 'read' && projectRoot) {
    const absCwd = resolve(projectRoot, cwdRel);
    if (!existsSync(absCwd)) {
      throw new Error(`read 任务工作目录不存在: ${cwdRel}`);
    }
  }

  const verify = Array.isArray(fields.verify) ? fields.verify.slice() : [];
  const files = Array.isArray(fields.files) ? fields.files.slice() : [];

  // rust: 可选显式声明，仅接受小写 true/false；未声明时为 null（区别于显式 rust: false）
  const rustExplicit = fields.rust !== undefined;
  let rust = null;
  if (rustExplicit) {
    if (fields.rust !== 'true' && fields.rust !== 'false') {
      throw new Error(`任务单 rust 必须为 true 或 false，收到: "${fields.rust}"`);
    }
    rust = fields.rust === 'true';
  }

  // network: 可选显式声明，仅接受小写 true/false；未声明时为 null（区别于显式 network: false）
  const networkExplicit = fields.network !== undefined;
  let network = null;
  if (networkExplicit) {
    if (fields.network !== 'true' && fields.network !== 'false') {
      throw new Error(`任务单 network 必须为 true 或 false，收到: "${fields.network}"`);
    }
    network = fields.network === 'true';
  }

  return {
    title,
    role,
    cwd: role === 'write' ? '.' : cwdRel,
    repo: repoRel,
    timeoutMinutes,
    verify,
    files,
    rust,
    rustExplicit,
    network,
    networkExplicit,
    body,
    rawText: text,
  };
}

export function loadTaskFile(filePath, opts = {}) {
  const absPath = resolve(String(filePath ?? ''));
  if (!existsSync(absPath)) {
    throw new Error(`任务单文件不存在: ${filePath}`);
  }
  const rawText = readFileSync(absPath, 'utf8');
  return {
    ...parseTaskMarkdown(rawText, opts),
    taskFilePath: absPath,
  };
}

export function buildInitialPrompt({ body, jobId, role, cwd, verify = [], files = [] }) {
  const cleanBody = String(body ?? '').trim();
  const verifyLines = verify.length > 0
    ? verify.map((c) => `  - ${c}`).join('\n')
    : '  - （无）';
  const filesText = files.length > 0 ? files.join(', ') : '（未限定）';

  const footer = [
    '---',
    '[subcli 任务约定]',
    `- 任务号：${jobId}`,
    `- 角色：${role}`,
    `- 工作目录：${cwd}`,
    `- 允许改动范围：${filesText}`,
    '- 验收命令清单：',
    verifyLines,
    '- NEEDS_CONTEXT 约定：需要决策或信息时请停手并以 NEEDS_CONTEXT: 开头列出问题',
  ].join('\n');

  return cleanBody ? `${cleanBody}\n\n${footer}` : footer;
}

function normalizeScopePath(p) {
  return String(p ?? '')
    .trim()
    .replace(/\\/g, '/')
    .replace(/^\.\//, '')
    .replace(/^\/+/, '');
}

function compileFilePattern(rawPattern) {
  const pat = normalizeScopePath(rawPattern);
  if (!pat) return null;

  if (!pat.includes('*') && !pat.includes('?')) {
    if (pat.endsWith('/')) {
      return (file) => file.startsWith(pat);
    }
    return (file) => file === pat || file.startsWith(`${pat}/`);
  }

  let rx = '^';
  for (let i = 0; i < pat.length; i += 1) {
    const ch = pat[i];
    if (ch === '*') {
      if (pat[i + 1] === '*') {
        if (pat[i + 2] === '/') {
          rx += '(?:.*/)?';
          i += 2;
        } else {
          rx += '.*';
          i += 1;
        }
      } else {
        rx += '[^/]*';
      }
    } else if (ch === '?') {
      rx += '[^/]';
    } else if ('\\^$.|+()[]{}'.includes(ch)) {
      rx += `\\${ch}`;
    } else {
      rx += ch;
    }
  }
  if (pat.endsWith('/')) {
    rx += '.*';
  }
  rx += '$';
  const re = new RegExp(rx);
  return (file) => re.test(file);
}

export function findOutOfScopeFiles(changedFiles, allowedPatterns) {
  if (!Array.isArray(allowedPatterns) || allowedPatterns.length === 0) return [];
  if (!Array.isArray(changedFiles) || changedFiles.length === 0) return [];
  const matchers = allowedPatterns.map(compileFilePattern).filter(Boolean);
  if (matchers.length === 0) return [];

  const outOfScope = [];
  for (const rawFile of changedFiles) {
    const file = normalizeScopePath(rawFile);
    if (!file) continue;
    const allowed = matchers.some((fn) => fn(file));
    if (!allowed) outOfScope.push(rawFile);
  }
  return outOfScope;
}
