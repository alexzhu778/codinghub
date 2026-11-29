// 目录白名单（承 v2 allowlist.mjs 语义，T009 恢复）：目标路径必须落在允许根之下
// 环境变量 INITIALIZER_ALLOWED_ROOTS（冒号分隔，默认 $HOME）。
// 语义：拒绝 `/`；目标用途（scaffold/save）必须严格在根之下（不允许根本身）；
// 浏览用途（browse/open）允许根本身。symlink 逃逸预检：既有目标的最近真实祖先必须仍在根内。

import { homedir } from 'node:os';
import { resolve } from 'node:path';
import fs from 'node:fs';

const ROOTS = (process.env.INITIALIZER_ALLOWED_ROOTS || homedir())
  .split(':').filter(Boolean).map((r) => resolve(r));

export function allowedRoots() {
  return [...ROOTS];
}

const under = (p, root) => p === root || p.startsWith(root + '/');

/** 浏览/读取用途：允许根本身 */
export function forBrowse(p) {
  const abs = resolve(p);
  if (abs === '/') return { ok: false, reason: '拒绝根目录 /' };
  const hit = ROOTS.find((r) => under(abs, r));
  if (!hit) return { ok: false, reason: `路径 ${abs} 不在允许根 ${ROOTS.join(':')} 之内` };
  return { ok: true, resolved: abs };
}

/** 目标用途（scaffold）：必须严格在根之下，且父目录存在可写 */
export function forTarget(p) {
  const b = forBrowse(p);
  if (!b.ok) return b;
  if (ROOTS.includes(b.resolved)) return { ok: false, reason: '不允许把允许根本身当目标' };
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
  const nearest = nearestExisting(file);
  const real = fs.realpathSync(nearest);
  const hit = ROOTS.find((r) => under(real, r));
  if (!hit) return { ok: false, reason: `真实路径 ${real} 逃出允许根（symlink 逃逸预检）` };
  return { ok: true };
}

function nearestExisting(p) {
  let cur = resolve(p);
  while (!fs.existsSync(cur)) cur = resolve(cur, '..');
  return cur;
}
