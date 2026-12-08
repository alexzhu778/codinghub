// 测试态写护卫（阶段 094 S2 / T424）——零依赖、零业务副作用。
//
// 契约：
//   · 仅导入 node 内建模块；绝不出现任何具体引擎名字面量（AT1：scripts/mail/** 间接引用同样干净）；
//   · 非测试态（CODINGHUB_TEST !== '1'）所有断言立即返回，零磁盘 I/O，生产行为零变化；
//   · 测试态只拒写「真实宿主注册表登记的项目根 / 项目内路径」与「真实注册表文件及其伴生锁/临时文件」；
//   · 真实注册表恒为宿主 ~/.config/codinghub/projects.json，绝不受 CODINGHUB_PROJECTS_FILE /
//     MULTI_CLI_PROJECTS_FILE 覆盖；CODINGHUB_TEST_REAL_REGISTRY 仅测试注入模拟注册表（追加，绝不替换）。

import { existsSync, readFileSync, realpathSync } from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { basename, dirname, isAbsolute, join, resolve, sep } from 'node:path';

/** 测试态判定：只认字符串 '1'（空值/其它值均视为非测试态）。 */
export function isTestMode(env = process.env) {
  return String(env?.CODINGHUB_TEST ?? '').trim() === '1';
}

/**
 * 尽力 realpath：目标不存在时逐级上溯到最近已存在祖先做 realpathSync，再拼回缺失尾段；
 * 全部失败兜底 resolve(targetPath)。
 */
export function safeRealpath(targetPath) {
  const resolved = resolve(String(targetPath ?? ''));
  try {
    return realpathSync(resolved);
  } catch { /* 目标尚不存在：继续逐级上溯 */ }
  const missing = [];
  let current = resolved;
  for (;;) {
    const parent = dirname(current);
    if (parent === current) return resolved;
    missing.push(basename(current));
    current = parent;
    try {
      const real = realpathSync(current);
      return join(real, ...missing.reverse());
    } catch { /* 继续上溯 */ }
  }
}

/**
 * 真实注册表路径（去重）：宿主 userInfo().homedir 与 homedir() 两条权威来源恒包含；
 * env.CODINGHUB_TEST_REAL_REGISTRY 非空时追加（仅供单测注入模拟注册表，绝不替换宿主路径）。
 */
export function getRealRegistryPaths(env = process.env) {
  const candidates = [];
  try {
    const hostHome = userInfo()?.homedir;
    if (typeof hostHome === 'string' && hostHome.trim()) {
      candidates.push(join(hostHome, '.config', 'codinghub', 'projects.json'));
    }
  } catch { /* 取不到宿主 home：退回 homedir() */ }
  try {
    const home = homedir();
    if (typeof home === 'string' && home.trim()) {
      candidates.push(join(home, '.config', 'codinghub', 'projects.json'));
    }
  } catch { /* ignore */ }
  const injected = typeof env?.CODINGHUB_TEST_REAL_REGISTRY === 'string'
    ? env.CODINGHUB_TEST_REAL_REGISTRY.trim()
    : '';
  if (injected) candidates.push(injected);

  const out = [];
  const seen = new Set();
  for (const candidate of candidates) {
    if (!candidate) continue;
    const abs = safeRealpath(candidate);
    if (seen.has(abs)) continue;
    seen.add(abs);
    out.push(abs);
  }
  return out;
}

/** 读取所有存在的真实注册表 JSON，提取合法绝对路径 projects[].dir（realpath 归一化去重；坏文件静默忽略）。 */
export function listRealRegisteredRoots(env = process.env) {
  const out = [];
  const seen = new Set();
  for (const registryPath of getRealRegistryPaths(env)) {
    try {
      if (!existsSync(registryPath)) continue;
      const parsed = JSON.parse(readFileSync(registryPath, 'utf8'));
      const list = Array.isArray(parsed?.projects) ? parsed.projects : [];
      for (const entry of list) {
        const dirRaw = typeof entry?.dir === 'string' ? entry.dir.trim() : '';
        if (!dirRaw || !isAbsolute(dirRaw)) continue;
        const abs = safeRealpath(dirRaw);
        if (seen.has(abs)) continue;
        seen.add(abs);
        out.push(abs);
      }
    } catch { /* 缺失/损坏 JSON 静默忽略 */ }
  }
  return out;
}

/** targetPath 是否等于/位于某条真实注册项目根内部；命中返回该 projDir，否则 null。 */
export function isRealRegisteredRoot(targetPath, env = process.env) {
  if (typeof targetPath !== 'string' || targetPath.trim() === '') return null;
  const targetAbs = safeRealpath(targetPath);
  for (const projDir of listRealRegisteredRoots(env)) {
    if (targetAbs === projDir || targetAbs.startsWith(projDir + sep)) return projDir;
  }
  return null;
}

/** targetPath 是否命中真实注册表本体或其同目录伴生文件（.lock / .tmp-* / .seed-*）；命中返回注册表路径。 */
export function isRealRegistryPath(targetPath, env = process.env) {
  if (typeof targetPath !== 'string' || targetPath.trim() === '') return null;
  const targetAbs = safeRealpath(targetPath);
  for (const registryPath of getRealRegistryPaths(env)) {
    if (targetAbs === registryPath) return registryPath;
    if (dirname(targetAbs) !== dirname(registryPath)) continue;
    const targetName = basename(targetAbs);
    const registryName = basename(registryPath);
    if (targetName === `${registryName}.lock`
      || targetName.startsWith(`${registryName}.tmp-`)
      || targetName.startsWith(`${registryName}.seed-`)) {
      return registryPath;
    }
  }
  return null;
}

/** 测试态拒写真实已登记项目（含其内部任意路径）；非测试态/空路径零行为、零磁盘 I/O。 */
export function assertWritableRoot(rootOrPath, op = 'write', env = process.env) {
  if (!isTestMode(env)) return;
  const raw = typeof rootOrPath === 'string' ? rootOrPath.trim() : '';
  if (!raw) return;
  const target = safeRealpath(raw);
  const matched = isRealRegisteredRoot(target, env);
  if (matched) {
    throw new Error(`[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）禁止写入真实已登记项目（${op}）: ${target} ∈ ${matched}`);
  }
}

/** 测试态拒写真实注册表（含 .lock / .tmp-* / .seed-* 伴生文件）；非测试态/空路径零行为、零磁盘 I/O。 */
export function assertWritableRegistry(registryPath, op = 'registry', env = process.env) {
  if (!isTestMode(env)) return;
  const raw = typeof registryPath === 'string' ? registryPath.trim() : '';
  if (!raw) return;
  const target = safeRealpath(raw);
  const matched = isRealRegistryPath(target, env);
  if (matched) {
    throw new Error(`[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）禁止写入真实注册表（${op}）: ${target}`);
  }
}
