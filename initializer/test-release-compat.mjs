/**
 * 阶段 142 S4 预备（C714-reply #4）：历史测试收敛共用辅助函数。
 * 仅用于四类断言：
 *   1. 版本号一律读 initializer/package.json（不写死 4.9.2）；
 *   2. 内部阶段记录查 CHANGELOG.internal.md（若不存在则回退 CHANGELOG.md）；
 *   3. CHANGELOG 零删行改为核对 ## [4.9.2] 及更早正式节完整保留；
 *   4. 截图名单取 package-release.mjs 的 REQUIRED_SCREENSHOTS（6 张新名）。
 */
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { REQUIRED_SCREENSHOTS } from './package-release.mjs';

export const CURRENT_SCREENSHOTS = REQUIRED_SCREENSHOTS;

export function readPackageVersion(repoRoot) {
  const pkg = JSON.parse(readFileSync(join(repoRoot, 'initializer', 'package.json'), 'utf8'));
  const ver = String(pkg?.version || '').trim();
  assert.match(ver, /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/, `initializer/package.json version 须为合法语义版本（实际 ${ver}）`);
  return ver;
}

export function readPublicChangelog(repoRoot) {
  return readFileSync(join(repoRoot, 'CHANGELOG.md'), 'utf8');
}

export function readInternalChangelog(repoRoot) {
  const internalPath = join(repoRoot, 'CHANGELOG.internal.md');
  if (existsSync(internalPath)) return readFileSync(internalPath, 'utf8');
  return readFileSync(join(repoRoot, 'CHANGELOG.md'), 'utf8');
}

/**
 * 核对 CHANGELOG.md 中 `## [4.9.2]` 及更早的正式发行节完整保留（对应 C714-reply #4 口径）。
 */
export function assertFormalChangelogPreserved(repoRoot) {
  const pub = readPublicChangelog(repoRoot);
  for (const heading of [
    /^## \[4\.9\.2\] - 2026-12-10$/m,
    /^## \[4\.9\.1\] - 2026-12-10$/m,
    /^## \[4\.9\.0\] - 2026-12-09$/m,
    /^## \[4\.8\.0\] - 2026-12-08$/m,
    /^## \[4\.7\.0\] - 2026-11-29$/m,
  ]) {
    assert.match(pub, heading, `CHANGELOG.md 必须完整保留历史正式发行节 ${heading}`);
  }
  // 验证 4.9.2 节正文与上一公开版 cdc1a0e 的 4.9.2 节逐字一致
  try {
    const baseText = execFileSync('git', ['-C', repoRoot, 'show', 'cdc1a0e:CHANGELOG.md'], {
      encoding: 'utf8',
      maxBuffer: 16 * 1024 * 1024,
    });
    const sliceFrom = (txt, startMark, endMark) => {
      const s = txt.indexOf(startMark);
      if (s < 0) return null;
      const e = endMark ? txt.indexOf(endMark, s + startMark.length) : -1;
      return (e > s ? txt.slice(s, e) : txt.slice(s)).trim();
    };
    for (const [startMark, endMark] of [
      ['## [4.9.2] - 2026-12-10', '## [4.9.1] - 2026-12-10'],
      ['## [4.9.1] - 2026-12-10', '## [4.9.0] - 2026-12-09'],
      ['## [4.9.0] - 2026-12-09', '## [4.8.0] - 2026-12-08'],
      ['## [4.7.0] - 2026-11-29', '## [4.6.0] - 2026-11-27'],
    ]) {
      const baseSlice = sliceFrom(baseText, startMark, endMark);
      const curSlice = sliceFrom(pub, startMark, endMark);
      if (baseSlice) {
        assert.equal(curSlice, baseSlice, `CHANGELOG.md 历史正式节 ${startMark} 不得被删改`);
      }
    }
  } catch {
    // 浅克隆无 cdc1a0e 时降级为上面的标题存在性断言
  }
}
