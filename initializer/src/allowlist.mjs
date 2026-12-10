// 目录白名单（承 v2 allowlist.mjs 语义，T009 恢复）：目标路径必须落在允许根之下
// 环境变量 INITIALIZER_ALLOWED_ROOTS（冒号分隔，默认 $HOME）。
// 语义：拒绝 `/`；目标用途（scaffold/save）必须严格在根之下（不允许根本身）；
// 浏览用途（browse/open）允许根本身。symlink 逃逸预检：既有目标的最近真实祖先必须仍在根内。

import { homedir } from 'node:os';
import { dirname, relative, resolve } from 'node:path';
import fs from 'node:fs';

function currentRoots() {
  return (process.env.INITIALIZER_ALLOWED_ROOTS || homedir())
    .split(':').filter(Boolean).map((r) => resolve(r));
}

export function allowedRoots() {
  return [...currentRoots()];
}

const under = (p, root) => p === root || p.startsWith(root + '/');

/**
 * 求目标的真实归属路径：对最近存在（含悬空软链）的祖先做 realpathSync；
 * 悬空软链（lstat 存在、realpath 失败）沿 readlinkSync 目标递归解析，
 * 仍逃出允许根的由调用方拒绝。软链环直接抛错（调用方按拒绝处理）。
 */
function checkedRealPath(absPath, seen = new Set()) {
  const abs = resolve(absPath);
  let cur = abs;
  for (;;) {
    try {
      fs.lstatSync(cur);
      break;
    } catch {
      const parent = resolve(cur, '..');
      if (parent === cur) break;
      cur = parent;
    }
  }
  const remainder = relative(cur, abs);
  try {
    const realBase = fs.realpathSync(cur);
    return remainder ? resolve(realBase, remainder) : realBase;
  } catch {
    let st = null;
    try { st = fs.lstatSync(cur); } catch { /* ignore */ }
    if (st && st.isSymbolicLink()) {
      if (seen.has(cur)) throw new Error(`符号链接环：${cur}`);
      seen.add(cur);
      const target = fs.readlinkSync(cur);
      const dest = resolve(dirname(cur), target);
      return checkedRealPath(remainder ? resolve(dest, remainder) : dest, seen);
    }
    // 非软链却 realpath 失败（竞态删除等）：退回词法路径，由根归属检查裁决。
    return abs;
  }
}

/** 允许根列表规范化为真实根：存在取 realpathSync，不存在沿最近存在祖先取真实归属。 */
function realRootsOf(roots) {
  return roots.map((r) => {
    try {
      return fs.realpathSync(r);
    } catch {
      try {
        return checkedRealPath(r);
      } catch {
        return r;
      }
    }
  });
}

function realPathOutsideRoots(abs, roots) {
  let real;
  try {
    real = checkedRealPath(abs);
  } catch (e) {
    return { outside: true, real: abs, error: e };
  }
  const realRoots = realRootsOf(roots);
  return { outside: !realRoots.some((r) => under(real, r)), real, realRoots };
}

/** 浏览/读取用途：允许根本身 */
export function forBrowse(p) {
  const abs = resolve(p);
  if (abs === '/') return { ok: false, reason: '拒绝根目录 /' };
  const roots = currentRoots();
  const hit = roots.find((r) => under(abs, r));
  if (!hit) return { ok: false, reason: `路径 ${abs} 不在允许根 ${roots.join(':')} 之内` };
  const chk = realPathOutsideRoots(abs, roots);
  if (chk.outside) {
    return { ok: false, reason: `真实路径 ${chk.real} 逃出允许根（symlink 逃逸预检）` };
  }
  return { ok: true, resolved: abs };
}

/** 目标用途（scaffold）：必须严格在根之下，且父目录存在可写 */
export function forTarget(p) {
  const b = forBrowse(p);
  if (!b.ok) return b;
  const roots = currentRoots();
  if (roots.includes(b.resolved)) return { ok: false, reason: '不允许把允许根本身当目标' };
  const chk = realPathOutsideRoots(b.resolved, roots);
  if (chk.outside) {
    return { ok: false, reason: `真实路径 ${chk.real} 逃出允许根（symlink 逃逸预检）` };
  }
  if (chk.realRoots && chk.realRoots.includes(chk.real)) {
    return { ok: false, reason: '不允许把允许根本身当目标' };
  }
  let parent = b.resolved;
  while (!fs.existsSync(parent)) parent = resolve(parent, '..');
  try {
    fs.accessSync(parent, fs.constants.W_OK);
  } catch {
    return { ok: false, reason: `父目录不可写：${parent}` };
  }
  return b;
}

/** 写回用途（save）：目标文件若已存在且是 symlink ⇒ 拒绝（逃逸预检精简版） */
export function forSaveFile(file) {
  try {
    const st = fs.lstatSync(file);
    if (st.isSymbolicLink()) return { ok: false, reason: `目标是符号链接，拒绝写入：${file}` };
  } catch {
    /* 不存在 = 新文件，放行 */
  }
  const roots = currentRoots();
  const chk = realPathOutsideRoots(resolve(file), roots);
  if (chk.outside) return { ok: false, reason: `真实路径 ${chk.real} 逃出允许根（symlink 逃逸预检）` };
  return { ok: true };
}
