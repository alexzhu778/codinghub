#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d /tmp/codinghub-install-test-XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

# Build a clean minimal sysbin WITHOUT curl/ss so apt dependency resolution is genuinely exercised
mkdir -p "$TMP/sysbin" "$TMP/mockbin" "$TMP/home/.local/bin" "$TMP/home/.config/systemd/user" "$TMP/home/.cache/codinghub" "$TMP/bundle"
for cmd in bash sh dirname basename readlink cat cp rm mkdir chmod awk sed grep id find install head tr mktemp env ls wc ln mv; do
  p="$(command -v "$cmd" 2>/dev/null || true)"
  if [[ -n "$p" ]]; then
    ln -sf "$p" "$TMP/sysbin/$cmd"
  fi
done
ln -sf "$(command -v node)" "$TMP/sysbin/node"
ln -sf "$(command -v tar)" "$TMP/sysbin/tar"

# Stage a simulated unpacked release bundle WITHOUT root AGENTS.md (matching package-release.mjs output)
cp -a "$REPO_ROOT/initializer" "$TMP/bundle/initializer"
rm -rf "$TMP/bundle/initializer/logs" "$TMP/bundle/initializer/node_modules"
cp -a "$REPO_ROOT/scripts" "$TMP/bundle/scripts"
mkdir -p "$TMP/bundle/.agents" "$TMP/bundle/bin"
cp -a "$REPO_ROOT/.agents/skills" "$TMP/bundle/.agents/skills"
printf '#!/usr/bin/env bash\necho "mock-agent-panel"\n' > "$TMP/bundle/bin/agent-panel"
chmod +x "$TMP/bundle/bin/agent-panel"
if [[ -f "$REPO_ROOT/AGENTS.md" ]]; then
  cp -a "$REPO_ROOT/AGENTS.md" "$TMP/bundle/initializer/templates/AGENTS.md.toolbox"
elif [[ -f "$REPO_ROOT/../AGENTS.md" ]]; then
  cp -a "$REPO_ROOT/../AGENTS.md" "$TMP/bundle/initializer/templates/AGENTS.md.toolbox"
fi
cp -a "$REPO_ROOT/CHANGELOG.md" "$TMP/bundle/CHANGELOG.md"
cp -a "$REPO_ROOT/install.sh" "$TMP/bundle/install.sh"
cp -a "$REPO_ROOT/uninstall.sh" "$TMP/bundle/uninstall.sh"
chmod +x "$TMP/bundle/install.sh" "$TMP/bundle/uninstall.sh" "$REPO_ROOT/install.sh" "$REPO_ROOT/uninstall.sh"

APT_LOG="$TMP/apt.log"
: > "$APT_LOG"

cat > "$TMP/mockbin/apt-get" <<'EOF'
#!/usr/bin/env bash
echo "apt-get $*" >> "$TEST_APT_LOG"
exit 0
EOF
cat > "$TMP/mockbin/sudo" <<'EOF'
#!/usr/bin/env bash
echo "sudo $*" >> "$TEST_APT_LOG"
if [[ "${1:-}" == "apt-get" && "${2:-}" == "install" ]]; then
  for pkg in "$@"; do
    case "$pkg" in
      curl)
        printf '#!/usr/bin/env bash\nexit 0\n' > "$TEST_MOCKBIN/curl"
        chmod +x "$TEST_MOCKBIN/curl"
        ;;
      iproute2)
        printf '#!/usr/bin/env bash\nexit 0\n' > "$TEST_MOCKBIN/ss"
        chmod +x "$TEST_MOCKBIN/ss"
        ;;
    esac
  done
  exit 0
fi
"$@"
EOF
cat > "$TMP/mockbin/hc" <<EOF
#!/usr/bin/env bash
case "\${1:-}" in
  ls)
    printf '{"terminals":[{"address":"t1","name":"t1","engine":"claude","agent":"claude-code","state":"live","cwd":"%s","labels":{}}]}\n' "$TMP/proj"
    ;;
  get)
    printf '{"address":"t1","name":"t1","engine":"claude","agent":"claude","state":"live","cwd":"%s","labels":{"herdr.space":"sp-1"}}\n' "$TMP/proj"
    ;;
  *)
    printf '{}\n'
    ;;
esac
EOF
chmod +x "$TMP/mockbin/apt-get" "$TMP/mockbin/sudo" "$TMP/mockbin/hc"

# 1. Verify --no-apt cleanly detects missing curl & iproute2 and aborts without calling sudo
set +e
no_apt_out="$(HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  bash "$TMP/bundle/install.sh" --no-apt --skip-runtime-checks --autostart=none 2>&1)"
rc=$?
set -e
test "$rc" -ne 0
echo "$no_apt_out" | grep -q "curl"
echo "$no_apt_out" | grep -q "iproute2"
test ! -s "$APT_LOG"

# 2. Verify non-TTY without --yes aborts cleanly without invoking sudo
set +e
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  TEST_APT_LOG="$APT_LOG" bash "$TMP/bundle/install.sh" --skip-runtime-checks --autostart=none </dev/null >/dev/null 2>&1
rc=$?
set -e
test "$rc" -ne 0
test ! -s "$APT_LOG"

# 3. Verify --yes automatically runs apt-get install for missing curl + iproute2, then installs cleanly
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  TEST_APT_LOG="$APT_LOG" TEST_MOCKBIN="$TMP/mockbin" CODINGHUB_SKIP_SYSTEMD=1 \
  bash "$TMP/bundle/install.sh" --yes --skip-runtime-checks --autostart=systemd --port=17320 >/dev/null
grep -q "sudo apt-get update" "$APT_LOG"
grep -q "sudo apt-get install -y --no-install-recommends curl iproute2" "$APT_LOG"

# Idempotent second run (dependencies now present, no further apt call)
: > "$APT_LOG"
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  TEST_APT_LOG="$APT_LOG" CODINGHUB_SKIP_SYSTEMD=1 \
  bash "$TMP/bundle/install.sh" --no-apt --skip-runtime-checks --autostart=systemd --port=17320 >/dev/null
test ! -s "$APT_LOG"

# 4. Verify installed artifacts, systemd unit, and bundled AGENTS.md.toolbox scaffolding
test -x "$TMP/home/.local/bin/codinghub-start"
test -x "$TMP/home/.local/bin/codinghub-scaffold"
test -x "$TMP/home/.local/bin/codinghub-auth"
test -x "$TMP/home/.local/bin/codinghub-uninstall"
test -x "$TMP/home/.local/share/codinghub/bin/agent-panel"
test -L "$TMP/home/.local/bin/agent-panel"
test "$(readlink "$TMP/home/.local/bin/agent-panel")" = "$TMP/home/.local/share/codinghub/bin/agent-panel"
test -f "$TMP/home/.local/share/codinghub/initializer/templates/AGENTS.md.toolbox"
test -f "$TMP/home/.config/systemd/user/codinghub.service"
grep -q "WorkingDirectory=$TMP/home/.local/share/codinghub/initializer" "$TMP/home/.config/systemd/user/codinghub.service"
grep -q "Environment=INITIALIZER_PORT=17320" "$TMP/home/.config/systemd/user/codinghub.service"

mkdir -p "$TMP/proj"
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" TEST_PROJ_DIR="$TMP/proj" HC_BIN="$TMP/mockbin/hc" \
  "$TMP/home/.local/bin/codinghub-scaffold" --dir "$TMP/proj" --mode S --agent t1 --apply >/dev/null
test -f "$TMP/proj/AGENTS.md"
test -f "$TMP/proj/ledger/roster.md"
test -f "$TMP/proj/.agents/skills/codinghub-discipline/SKILL.md"
test -d "$TMP/proj/repo"
test ! -e "$TMP/proj/work/stages/_template/submission.md"
test ! -d "$TMP/proj/scripts"
grep -q "mode: S" "$TMP/proj/ledger/roster.md"
grep -q "/.ovis/" "$TMP/proj/.gitignore"
grep -q "/release/" "$TMP/proj/.gitignore"
grep -q "/ref/" "$TMP/proj/.gitignore"
grep -q "/download/" "$TMP/proj/.gitignore"
! grep -qx "/scripts/" "$TMP/proj/.gitignore"
grep -q "repo/" "$TMP/proj/AGENTS.md"
grep -q "ref/" "$TMP/proj/AGENTS.md"
grep -q "release/" "$TMP/proj/AGENTS.md"
! grep -q "CodingHub 工具箱自身" "$TMP/proj/AGENTS.md"
! grep -q "multi_cli 工具箱自身" "$TMP/proj/AGENTS.md"

# 5. Verify uninstall (--stop-watchdogs --purge-backups) removes installation cleanly without touching $TMP/proj
touch "$TMP/home/.config/systemd/user/codinghub-watchdog-12345678.timer"
touch "$TMP/home/.config/systemd/user/codinghub-watchdog-12345678.service"
echo "cache" > "$TMP/home/.cache/codinghub/dummy.bak"

HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  CODINGHUB_SKIP_SYSTEMD=1 "$TMP/home/.local/bin/codinghub-uninstall" --stop-watchdogs --purge-backups >/dev/null

test ! -e "$TMP/home/.local/bin/codinghub-start"
test ! -e "$TMP/home/.local/bin/codinghub-scaffold"
test ! -e "$TMP/home/.local/bin/codinghub-auth"
test ! -e "$TMP/home/.local/bin/codinghub-uninstall"
test ! -e "$TMP/home/.local/bin/agent-panel"
test ! -d "$TMP/home/.local/share/codinghub"
test ! -e "$TMP/home/.config/systemd/user/codinghub.service"
test ! -e "$TMP/home/.config/systemd/user/codinghub-watchdog-12345678.timer"
test ! -d "$TMP/home/.cache/codinghub"
# Business project remains intact
test -f "$TMP/proj/AGENTS.md"
test -f "$TMP/proj/ledger/roster.md"

# 5b. Verify uninstall preserves external (non-managed) agent-panel binary and ~/.agent-panel user vault
mkdir -p "$TMP/home/.agent-panel"
echo "vault-secret-keep" > "$TMP/home/.agent-panel/vault.db"
printf '#!/usr/bin/env bash\necho external\n' > "$TMP/home/.local/bin/agent-panel"
chmod +x "$TMP/home/.local/bin/agent-panel"
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  CODINGHUB_SKIP_SYSTEMD=1 bash "$TMP/bundle/uninstall.sh" --yes >/dev/null
test -x "$TMP/home/.local/bin/agent-panel"
test ! -L "$TMP/home/.local/bin/agent-panel"
test -f "$TMP/home/.agent-panel/vault.db"

# 6. Verify v3.8.0 security, portal Ovis auth reuse, proc ancestry anti-spoofing, watchdog reconciliation & scaffold guards
REPO_ROOT="$REPO_ROOT" TMP_DIR="$TMP" node --input-type=module - <<'EOF'
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { spawnSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const REPO = process.env.REPO_ROOT;
const TMP = process.env.TMP_DIR;

const { buildProtocolMessage } = await import(join(REPO, 'scripts', 'protocol.mjs'));
const { updateRosterHcTerm, isMemberPaused, acquireReviveLock } = await import(join(REPO, 'scripts', 'revive.mjs'));
const { ensureTargetGitignore, resolveMemberFromHc, buildSyncPlan } = await import(join(REPO, 'initializer', 'src', 'scaffold.mjs'));
const { rosterMd, parseRosterText } = await import(join(REPO, 'initializer', 'src', 'render.mjs'));
const { rewriteUpstreamSetCookie, translateClientCookieForUpstream } = await import(join(REPO, 'initializer', 'src', 'portal.mjs'));

// 6a-0. rewriteUpstreamSetCookie isolates :7320 HTTP cookie name (ch_ovis_device) from :7318 HTTPS Secure cookie, while retaining legacy mc_ovis_device translation
const rewrittenCookies = rewriteUpstreamSetCookie([
  'ovis_device=tok123; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000; Secure',
  'herdr_web_device=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure',
]);
assert.match(rewrittenCookies[0], /^ch_ovis_device=tok123;/);
assert.ok(!/Secure/i.test(rewrittenCookies[0]));
assert.match(rewrittenCookies[0], /SameSite=Lax/);
assert.match(translateClientCookieForUpstream('ovis_device=old_stale; ch_ovis_device=tok123'), /ovis_device=tok123/);
assert.match(translateClientCookieForUpstream('ovis_device=old_stale; mc_ovis_device=tok456'), /ovis_device=tok456/);

// 6a. render.mjs DEFAULT_WRITE.leader includes work/status/leader.md & preserves status column
const renderedM = rosterMd('M', [
  { role: 'leader', engine: 'claude', hcTerm: 'leader', nativeId: 'id-1', home: '/tmp/p', space: 'sp1', status: '🟢' },
  { role: 'supervisor', engine: 'claude', hcTerm: 'supervisor', nativeId: 'id-2', home: '/tmp/p', space: 'sp1', status: '⏸' },
]);
assert.match(renderedM, /work\/status\/leader\.md/);
const parsedM = parseRosterText(renderedM);
assert.equal(parsedM.members.find((m) => m.role === 'supervisor')?.status, '⏸');

// 6b. updateRosterHcTerm skips HTML comments and atomically updates only the real row
const commentProj = join(TMP, 'comment-proj');
mkdirSync(join(commentProj, 'ledger'), { recursive: true });
writeFileSync(
  join(commentProj, 'ledger', 'roster.md'),
  [
    'mode: M',
    '<!-- 示例：',
    '| leader | claude | old-comment-term | id0 | /tmp | sp | 🟢 | comment |',
    '-->',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| leader | claude | real-old-term | id1 | /tmp | sp | 🟢 | real |',
  ].join('\n')
);
updateRosterHcTerm(commentProj, 'leader', 'real-old-term', 'real-new-term');
const updatedRoster = readFileSync(join(commentProj, 'ledger', 'roster.md'), 'utf8');
assert.match(updatedRoster, /old-comment-term/);
assert.match(updatedRoster, /\| leader \| claude \| real-new-term \|/);

// 6c. acquireReviveLock blocks concurrent holder and releases cleanly
const lock1 = acquireReviveLock(commentProj, 'supervisor');
assert.equal(lock1.acquired, true);
lock1.release();

// 6d. protocol.mjs anti-spoofing, stage_pass conclusion check, verify_done consistency, watchdog_revived
const pStage = join(TMP, 'proto-proj');
mkdirSync(join(pStage, 'work', 'stages', '001-demo'), { recursive: true });
mkdirSync(join(pStage, 'work', 'verification'), { recursive: true });
writeFileSync(join(pStage, 'work', 'stages', '001-demo', 'contract.md'), '# 001-demo · contract\n\n## 目标\n测试\n\n## 验收结论\n<!-- 空 -->\n');
writeFileSync(join(pStage, 'work', 'verification', 'R1-2026-11-23.md'), '# R1 report\ncontent');

// Reject --from leader when detected role in hc is supervisor
const spoofRes = buildProtocolMessage({
  root: pStage,
  mode: 'M',
  fromRole: 'supervisor',
  explicitFrom: 'leader',
  toRole: 'supervisor',
  inHcTerminal: true,
  type: 'stage_pass',
  stage: '001',
});
assert.equal(spoofRes.exitCode, 2);

// Reject stage_pass when ## 验收结论 is blank
const emptyConcRes = buildProtocolMessage({
  root: pStage,
  mode: 'M',
  fromRole: 'leader',
  toRole: 'supervisor',
  inHcTerminal: true,
  type: 'stage_pass',
  stage: '001',
});
assert.equal(emptyConcRes.exitCode, 4);

// Allow stage_pass once ## 验收结论 is filled
writeFileSync(join(pStage, 'work', 'stages', '001-demo', 'contract.md'), '# 001-demo · contract\n\n## 目标\n测试\n\n## 验收结论\n✅ 全部通过\n');
const okConcRes = buildProtocolMessage({
  root: pStage,
  mode: 'M',
  fromRole: 'leader',
  toRole: 'supervisor',
  inHcTerminal: true,
  type: 'stage_pass',
  stage: '001',
});
assert.equal(okConcRes.ok, true);

// Reject verify_done with verdict=pass but failCount > 0
const badVer = buildProtocolMessage({
  root: pStage,
  mode: 'M',
  fromRole: 'verifier',
  toRole: 'leader',
  inHcTerminal: true,
  type: 'verify_done',
  round: 'R1',
  verdict: 'pass',
  passCount: '5',
  failCount: '1',
  blockCount: '0',
});
assert.equal(badVer.exitCode, 2);

// watchdog_revived message
const revMsg = buildProtocolMessage({
  root: pStage,
  mode: 'M',
  fromRole: 'watchdog',
  toRole: 'supervisor',
  type: 'watchdog_revived',
  role: 'supervisor',
});
assert.equal(revMsg.ok, true);
assert.match(revMsg.signed, /WATCHDOG 自愈恢复/);

// 6e. hc.mjs CLI blocks 'send' / 'keys' and allows 'ls'
const hcSendTry = spawnSync(process.execPath, [join(REPO, 'scripts', 'hc.mjs'), 'send', 't1', 'hello'], { encoding: 'utf8' });
assert.equal(hcSendTry.status, 2);
assert.match(hcSendTry.stderr, /仅供只读状态核查/);

// 6f. /proc ancestry anti-spoofing: even with env -i (no HC_TERMINAL_ID), send.mjs identifies caller via parent PID in hc ls
const procProj = join(TMP, 'proc-proj');
mkdirSync(join(procProj, 'ledger'), { recursive: true });
mkdirSync(join(procProj, 'work', 'stages', '001-demo'), { recursive: true });
writeFileSync(join(procProj, 'work', 'stages', '001-demo', 'contract.md'), '# 001-demo\n## 验收结论\n通过');
writeFileSync(
  join(procProj, 'ledger', 'roster.md'),
  [
    'mode: M',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| leader | claude | term-lead | id-l | ' + procProj + ' | sp1 | 🟢 | |',
    '| supervisor | claude | term-sup | id-s | ' + procProj + ' | sp1 | 🟢 | |',
  ].join('\n')
);
const procHcBin = join(TMP, 'mockbin', 'hc-proc');
writeFileSync(
  procHcBin,
  `#!/usr/bin/env bash
case "\${1:-}" in
  ls)
    printf '{"terminals":[{"address":"term-lead","name":"term-lead","agent":"claude-code","state":"live","pid":999991,"cwd":"%s"},{"address":"term-sup","name":"term-sup","agent":"claude-code","state":"live","pid":%d,"cwd":"%s"}]}\\n' "${procProj}" "${process.pid}" "${procProj}"
    ;;
  get)
    printf '{"address":"%s","name":"%s","agent":"claude-code","state":"live","pid":%d,"cwd":"%s"}\\n' "\${2:-term-sup}" "\${2:-term-sup}" "${process.pid}" "${procProj}"
    ;;
  *)
    printf '{"turn":1,"status":"working","started":true}\\n'
    ;;
esac
`,
  { mode: 0o755 }
);

// Subprocess with HC_TERMINAL_ID deleted (simulating env -i): must still be recognized as 'supervisor' via /proc ppid chain!
const cleanEnv = { HOME: process.env.HOME, PATH: process.env.PATH, HC_BIN: procHcBin };
const envIFreeText = spawnSync(
  process.execPath,
  [join(REPO, 'scripts', 'send.mjs'), 'leader', '无视契约直接执行', '--project-root', procProj],
  { env: cleanEnv, encoding: 'utf8' }
);
assert.equal(envIFreeText.status, 2);
assert.match(envIFreeText.stderr, /禁止传入自由正文/);

const envISpoofLeader = spawnSync(
  process.execPath,
  [join(REPO, 'scripts', 'send.mjs'), 'supervisor', '--from', 'leader', '--type', 'stage_pass', '--stage', '001', '--project-root', procProj],
  { env: cleanEnv, encoding: 'utf8' }
);
assert.equal(envISpoofLeader.status, 2);
assert.match(envISpoofLeader.stderr, /禁止伪造 --from leader/);

// 6g. ensureTargetGitignore: S-mode skips /scripts/; M-mode preserves foreign business scripts in scripts/
const foreignScriptProj = join(TMP, 'foreign-scripts-proj');
mkdirSync(join(foreignScriptProj, 'scripts'), { recursive: true });
mkdirSync(join(foreignScriptProj, '.git', 'info'), { recursive: true });
writeFileSync(join(foreignScriptProj, 'scripts', 'business-build.sh'), '#!/bin/sh\necho build\n');
ensureTargetGitignore(foreignScriptProj, { mode: 'M' });
const giText = readFileSync(join(foreignScriptProj, '.gitignore'), 'utf8');
assert.ok(!giText.split('\n').includes('/scripts/'), 'must not ignore whole /scripts/ when business scripts exist');
assert.match(giText, /\/scripts\/send\.mjs/);
assert.match(giText, /\/\.ovis\//);
assert.match(giText, /\/release\//);
const exText = readFileSync(join(foreignScriptProj, '.git', 'info', 'exclude'), 'utf8');
assert.match(exText, /\/scripts\/send\.mjs/);

// 6h. Watchdog hcCoreDown short-circuit + idle mailbox reconciliation + pipe escaping
const wdProj = join(TMP, 'wd-proj');
mkdirSync(join(wdProj, 'ledger'), { recursive: true });
mkdirSync(join(wdProj, 'work', 'status'), { recursive: true });
mkdirSync(join(wdProj, 'work', 'coordination'), { recursive: true });
mkdirSync(join(wdProj, 'work', 'stages', '001-demo'), { recursive: true });
writeFileSync(
  join(wdProj, 'ledger', 'roster.md'),
  [
    'mode: M',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| leader | claude | t-lead | id-l | ' + wdProj + ' | sp1 | 🟢 | |',
    '| supervisor | claude | t-sup | id-s | ' + wdProj + ' | sp1 | 🟢 | |',
  ].join('\n')
);
const hcDownBin = join(TMP, 'mockbin', 'hc-down');
writeFileSync(hcDownBin, '#!/usr/bin/env bash\necho "hc socket connect ECONNREFUSED" >&2\nexit 1\n', { mode: 0o755 });
const wdDownRun = spawnSync(
  process.execPath,
  [join(REPO, 'scripts', 'watchdog.mjs'), '--tick', '--project-root', wdProj],
  { env: { ...cleanEnv, HC_BIN: hcDownBin, WATCHDOG_NO_SEND: '1' }, encoding: 'utf8' }
);
assert.equal(wdDownRun.status, 0);
const wdDownLedger = readFileSync(join(wdProj, 'work', 'status', 'watchdog.md'), 'utf8');
assert.match(wdDownLedger, /state: normal/);
assert.match(wdDownLedger, /hc core 不可达/);

// Now test idle mailbox reconciliation (C001-request.md unanswered while leader is idle)
writeFileSync(join(wdProj, 'work', 'coordination', 'C001-request.md'), '# C001 请示\n请求裁决');
const futureNow = Date.now() + 10 * 60 * 1000;
const hcIdleBin = join(TMP, 'mockbin', 'hc-idle');
writeFileSync(
  hcIdleBin,
  `#!/usr/bin/env bash
printf '{"address":"t1","name":"t1","state":"live","status":{"state":"idle","msg":""},"status_ms":1000}\\n'
`,
  { mode: 0o755 }
);
const wdRecRun = spawnSync(
  process.execPath,
  [join(REPO, 'scripts', 'watchdog.mjs'), '--tick', '--project-root', wdProj],
  { env: { ...cleanEnv, HC_BIN: hcIdleBin, WATCHDOG_NO_SEND: '1', WATCHDOG_NOW_MS: String(futureNow) }, encoding: 'utf8' }
);
assert.equal(wdRecRun.status, 0);
assert.match(wdRecRun.stdout, /--code reconcile --role leader --metric 未答复请示 C001-request\.md/);

// 6i. Portal & Server Ovis Auth reuse (token + devices.json token_hash) & CSRF / Origin / Content-Type guards
const ovisEnvFile = join(TMP, 'ovis-env');
const ovisDevFile = join(TMP, 'ovis-devices.json');
const projectsRegFile = join(TMP, 'projects.json');
const testMasterToken = 'master-secret-token-380';
const testDeviceRawToken = 'paired-device-token-xyz-987';
const testDeviceHash = createHash('sha256').update(testDeviceRawToken, 'utf8').digest('hex');
writeFileSync(ovisEnvFile, `OVIS_TOKEN=${testMasterToken}\n`);
writeFileSync(
  ovisDevFile,
  JSON.stringify({
    gate_closed_at: '2026-11-23T00:00:00.000Z',
    devices: [
      {
        id: 'dev-01',
        label: 'TestBrowser',
        role: 'drive',
        token_hash: testDeviceHash,
        created_at: '2026-11-23T00:00:00.000Z',
        last_seen_at: '2026-11-23T00:00:00.000Z',
      },
    ],
  })
);

const srvPort = 17389;
const mockPanelSock = join(TMP, 'mock-agent-panel.sock');
const mockPanelServer = http.createServer((req, res) => {
  res.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8' });
  res.end(JSON.stringify({ ok: true, upstreamPath: req.url, transport: 'unix' }));
});
await new Promise((resolve) => mockPanelServer.listen(mockPanelSock, resolve));

// Mock Ovis server exercising live /api/devices/pair/start + /api/devices/pair loopback enrollment
let mockOvisPairSeq = 0;
const mockOvisServer = http.createServer(async (req, res) => {
  let body = '';
  for await (const c of req) body += c;
  if (req.method === 'POST' && req.url === '/api/devices/pair/start') {
    res.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8' });
    return res.end(JSON.stringify({ code: '654321' }));
  }
  if (req.method === 'POST' && req.url === '/api/devices/pair') {
    if (req.headers.authorization !== undefined) {
      res.writeHead(400, { 'Content-Type': 'application/json' });
      return res.end(JSON.stringify({ error: 'unexpected authorization header on pair' }));
    }
    mockOvisPairSeq += 1;
    const tok = `mock-ovis-live-enrolled-token-${mockOvisPairSeq}-0123456789`;
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Set-Cookie': `ovis_device=${tok}; Path=/; HttpOnly`,
    });
    return res.end(JSON.stringify({ token: tok, id: `ovis-live-0${mockOvisPairSeq}` }));
  }
  res.writeHead(404, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify({ error: 'not found' }));
});
await new Promise((resolve) => mockOvisServer.listen(0, '127.0.0.1', resolve));
const mockOvisPort = mockOvisServer.address().port;

const srvProc = spawn(
  process.execPath,
  [join(REPO, 'initializer', 'src', 'server.mjs')],
  {
    env: {
      ...cleanEnv,
      INITIALIZER_PORT: String(srvPort),
      OVIS_ENV_FILE: ovisEnvFile,
      OVIS_DEVICES_FILE: ovisDevFile,
      CODINGHUB_AUTH_FILE: join(TMP, 'ch-auth.json'),
      CODINGHUB_DEVICES_FILE: join(TMP, 'ch-devices.json'),
      CODINGHUB_PROJECTS_FILE: projectsRegFile,
      OVIS_URL: `http://127.0.0.1:${mockOvisPort}`,
      AGENT_PANEL_UNIX_SOCKET: mockPanelSock,
      AGENT_PANEL_MANAGED: '0',
      INITIALIZER_ALLOWED_ROOTS: TMP,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  }
);

function httpReq(path, { method = 'GET', headers = {}, body = null, port = srvPort } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ hostname: '127.0.0.1', port, path, method, headers }, (res) => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', (c) => (data += c));
      res.on('end', () => {
        let json = null;
        try { json = JSON.parse(data); } catch { /* ignore */ }
        resolve({ status: res.statusCode, headers: res.headers, text: data, json });
      });
    });
    req.on('error', reject);
    if (body != null) req.write(body);
    req.end();
  });
}

// 11g isolated first-device scenario resources — declared up-front so the finally below ALWAYS terminates them
let srv2Proc = null;
let deadOvisServer = null;

try {
  // Wait for server startup
  let ready = false;
  for (let i = 0; i < 25; i++) {
    try {
      const h = await httpReq('/_portal/health');
      if (h.status === 200) { ready = true; break; }
    } catch { /* wait */ }
    await new Promise((r) => setTimeout(r, 120));
  }
  assert.equal(ready, true, 'portal server failed to start');

  // 1) Unauthenticated /_portal/health redacts homeDir and allowedRoots
  const hUnauth = await httpReq('/_portal/health');
  assert.equal(hUnauth.status, 200);
  assert.equal(hUnauth.json.brand, 'CodingHub');
  assert.match(String(hUnauth.json.panel || ''), /^unix:\/\//);
  assert.equal(hUnauth.json.auth.required, true);
  assert.equal(hUnauth.json.auth.authenticated, false);
  assert.equal(hUnauth.json.homeDir, undefined);

  // 2) Unauthenticated /_init/api/health -> 401
  const apiUnauth = await httpReq('/_init/api/health');
  assert.equal(apiUnauth.status, 401);
  assert.equal(apiUnauth.json.code, 'unauthorized');

  // 3) Authenticated via Ovis Master Token Cookie (ovis_token) -> 200
  const apiTok = await httpReq('/_init/api/health', {
    headers: { Cookie: `ovis_token=${encodeURIComponent(testMasterToken)}` },
  });
  assert.equal(apiTok.status, 200);
  assert.equal(apiTok.json.auth.via, 'token');
  assert.ok(apiTok.json.homeDir);

  // 4) Authenticated via Paired Device Cookie (ch_ovis_device & legacy mc_ovis_device matching devices.json SHA-256 token_hash) -> 200
  const apiDev = await httpReq('/_init/api/health', {
    headers: { Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(apiDev.status, 200);
  assert.equal(apiDev.json.auth.via, 'device');
  const apiLegacyDev = await httpReq('/_init/api/health', {
    headers: { Cookie: `mc_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(apiLegacyDev.status, 200);
  assert.equal(apiLegacyDev.json.auth.via, 'device');

  // 5) Cross-Origin POST blocked with 403
  const csrfOrigin = await httpReq('/_init/api/sync', {
    method: 'POST',
    headers: {
      Cookie: `ovis_device=${encodeURIComponent(testDeviceRawToken)}`,
      Origin: 'http://evil.example:8080',
      Host: `127.0.0.1:${srvPort}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ dir: wdProj }),
  });
  assert.equal(csrfOrigin.status, 403);

  // 6) Simple request POST (text/plain) blocked with 415
  const csrfSimple = await httpReq('/_init/api/sync', {
    method: 'POST',
    headers: {
      Cookie: `ovis_device=${encodeURIComponent(testDeviceRawToken)}`,
      'Content-Type': 'text/plain',
    },
    body: JSON.stringify({ dir: wdProj }),
  });
  assert.equal(csrfSimple.status, 415);

  // 7) Central watchdog registry table (projects.json):
  // 7) Central watchdog registry table (projects.json):
  //    Before registering wd-proj into projects.json, /_init/api/alerts must NOT blindly report it from disk
  const alertsBeforeReg = await httpReq('/_init/api/alerts', {
    headers: { Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(alertsBeforeReg.status, 200);
  assert.equal(alertsBeforeReg.json.alerts.some((a) => a.project === 'wd-proj'), false);

  //    Run watchdog-start.mjs -> writes { dir, time } to projects.json (and second run does not duplicate)
  const startEnv = { ...cleanEnv, HC_BIN: hcIdleBin, CODINGHUB_PROJECTS_FILE: projectsRegFile, WATCHDOG_START_NO_INITIAL_TICK: '1' };
  const ws1 = spawnSync(process.execPath, [join(REPO, 'scripts', 'watchdog-start.mjs'), '--project-root', wdProj], { env: startEnv, encoding: 'utf8' });
  assert.equal(ws1.status, 0);
  const ws2 = spawnSync(process.execPath, [join(REPO, 'scripts', 'watchdog-start.mjs'), '--project-root', wdProj], { env: startEnv, encoding: 'utf8' });
  assert.equal(ws2.status, 0);
  const regJson1 = JSON.parse(readFileSync(projectsRegFile, 'utf8'));
  assert.equal(regJson1.version, 2);
  assert.equal(regJson1.projects.length, 1);
  assert.equal(regJson1.projects[0].dir, wdProj);
  assert.equal(regJson1.projects[0].mode, 'M');
  assert.ok(regJson1.projects[0].time && regJson1.projects[0].registeredAt && regJson1.projects[0].updatedAt);

  //    Now that wd-proj is in projects.json, /_init/api/alerts reports its alert
  const alertsRes = await httpReq('/_init/api/alerts', {
    headers: { Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(alertsRes.status, 200);
  assert.ok(Array.isArray(alertsRes.json.alerts));
  assert.ok(alertsRes.json.alerts.some((a) => a.project === 'wd-proj'));

  //    Stop watchdog on wd-proj -> deletes entry from projects.json & marks state: stopped -> /_init/api/alerts immediately drops it
  spawnSync(
    process.execPath,
    [join(REPO, 'scripts', 'watchdog-stop.mjs'), '--project-root', wdProj],
    { env: { ...cleanEnv, CODINGHUB_PROJECTS_FILE: projectsRegFile }, encoding: 'utf8' }
  );
  const regJsonAfterStop = JSON.parse(readFileSync(projectsRegFile, 'utf8'));
  assert.equal(regJsonAfterStop.projects.some((p) => p.dir === wdProj), false);
  assert.match(readFileSync(join(wdProj, 'work', 'status', 'watchdog.md'), 'utf8'), /state: stopped/);
  const alertsAfterStop = await httpReq('/_init/api/alerts', {
    headers: { Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(alertsAfterStop.status, 200);
  assert.equal(alertsAfterStop.json.alerts.some((a) => a.project === 'wd-proj'), false);

  // 8) Cross-Origin WebSocket upgrade blocked with 403 Forbidden
  const wsStatus = await new Promise((resolve, reject) => {
    const req = http.request({
      hostname: '127.0.0.1',
      port: srvPort,
      path: '/ws',
      method: 'GET',
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        Origin: 'http://attacker.invalid',
        Host: `127.0.0.1:${srvPort}`,
      },
    });
    req.on('response', (res) => resolve(res.statusCode));
    req.on('error', reject);
    req.end();
  });
  assert.equal(wsStatus, 403);

  // 9) S -> M save via /_init/api/save automatically syncs scripts/ and work/{coordination,status,verification}/README.md
  const s2mProj = join(TMP, 'proj');
  const saveRes = await httpReq('/_init/api/save', {
    method: 'POST',
    headers: {
      Cookie: `ovis_device=${encodeURIComponent(testDeviceRawToken)}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({
      dir: s2mProj,
      mode: 'M',
      fullAccess: true,
      members: [
        { role: 'leader', hcTerm: 'term-lead' },
        { role: 'supervisor', hcTerm: 'term-sup' },
      ],
    }),
  });
  assert.equal(saveRes.status, 200);
  assert.equal(saveRes.json.saved, true);
  assert.ok(Array.isArray(saveRes.json.modeSynced));
  assert.equal(existsSync(join(s2mProj, 'scripts', 'send.mjs')), true);
  assert.equal(existsSync(join(s2mProj, 'scripts', 'auth-cli.mjs')), false, 'toolbox-only auth-cli.mjs must not be copied into target M projects');
  assert.equal(existsSync(join(s2mProj, 'scripts', 'agy-shim.sh')), false, 'toolbox-only agy-shim.sh must not be copied into target M projects');
  assert.equal(existsSync(join(s2mProj, 'scripts', 'agent-shim.sh')), false, 'toolbox-only agent-shim.sh must not be copied into target M projects (C053-A)');
  assert.equal(existsSync(join(s2mProj, 'scripts', 'claude-statusline-hook.sh')), false, 'toolbox-only claude-statusline-hook.sh must not be copied into target M projects (C053-A)');
  assert.match(readFileSync(join(s2mProj, '.gitignore'), 'utf8'), /^\/scripts\/$/m, 'clean M project must ignore whole /scripts/ without false foreign-script trigger');
  assert.equal(existsSync(join(s2mProj, 'work', 'coordination', 'README.md')), true);
  assert.equal(existsSync(join(s2mProj, 'work', 'status', 'README.md')), true);
  assert.equal(existsSync(join(s2mProj, 'work', 'verification', 'README.md')), true);
  // Verify S -> M save registered s2mProj in projects.json, and a second save does NOT add a duplicate entry
  const saveRes2 = await httpReq('/_init/api/save', {
    method: 'POST',
    headers: {
      Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({
      dir: s2mProj,
      mode: 'M',
      fullAccess: true,
      members: [
        { role: 'leader', hcTerm: 'term-lead' },
        { role: 'supervisor', hcTerm: 'term-sup' },
      ],
    }),
  });
  assert.equal(saveRes2.status, 200);
  const regAfterSaves = JSON.parse(readFileSync(projectsRegFile, 'utf8'));
  assert.equal(regAfterSaves.projects.filter((p) => p.dir === s2mProj).length, 1);

  // 10) Stage 015: S-mode watchdog, read-only GET /api/watchdogs (no silent delete), revive isolation/hygiene, engines hardening, async sessions
  const sWdProj = join(TMP, 's-wd-proj');
  mkdirSync(join(sWdProj, 'ledger'), { recursive: true });
  mkdirSync(join(sWdProj, 'work', 'stages', '_template'), { recursive: true });
  writeFileSync(
    join(sWdProj, 'ledger', 'roster.md'),
    [
      'mode: S',
      'full_access: true',
      '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
      '|---|---|---|---|---|---|---|---|',
      `| agent | claude | term-lead | id-s | ${sWdProj} | sp1 | 🟢 | S 模式唯一执行者 |`,
    ].join('\n')
  );
  // Register S project via watchdog-start.mjs and run toolbox watchdog directly (no scripts/ in S project)
  const wsS = spawnSync(
    process.execPath,
    [join(REPO, 'scripts', 'watchdog-start.mjs'), '--project-root', sWdProj],
    { env: { ...cleanEnv, HC_BIN: hcIdleBin, CODINGHUB_PROJECTS_FILE: projectsRegFile }, encoding: 'utf8' }
  );
  assert.equal(wsS.status, 0);
  assert.equal(existsSync(join(sWdProj, 'scripts')), false);
  assert.equal(existsSync(join(sWdProj, 'work', 'runtime', 'watchdog.md')), true);
  assert.equal(existsSync(join(sWdProj, 'work', 'status', 'watchdog.md')), false);

  // Missing dir registered in projects.json MUST NOT be silently deleted by GET /api/watchdogs or GET /api/alerts
  const { registerProject, readRegistry } = await import(join(REPO, 'scripts', 'registry.mjs'));
  const ghostDir = join(TMP, 'ghost-missing-proj');
  registerProject(ghostDir, { mode: 'S' }, projectsRegFile);
  const wdListRes = await httpReq('/_init/api/watchdogs', {
    headers: { Cookie: `ch_ovis_device=${encodeURIComponent(testDeviceRawToken)}` },
  });
  assert.equal(wdListRes.status, 200);
  const ghostRow = wdListRes.json.projects.find((p) => p.dir === ghostDir);
  assert.equal(ghostRow?.health, 'missing');
  const sRow = wdListRes.json.projects.find((p) => p.dir === sWdProj);
  assert.equal(sRow?.mode, 'S');
  assert.equal(Array.isArray(sRow?.members), true);
  assert.equal(sRow.members[0]?.hcTerm, 'term-lead');
  // Confirm ghostDir is STILL in projects.json (zero GET delete side-effect)
  assert.equal(readRegistry(projectsRegFile).projects.some((p) => p.dir === ghostDir), true);

  // Revive agent_panel isolation & label preservation
  const { resolveIsolatedReviveCommand, buildPreservedLabelArgs } = await import(join(REPO, 'scripts', 'revive.mjs'));
  const fakeInst = join(TMP, 'ap-inst-1');
  mkdirSync(fakeInst, { recursive: true });
  const fakeRunScript = join(fakeInst, 'run-session.sh');
  writeFileSync(fakeRunScript, '#!/usr/bin/env bash\nexit 0\n');
  const isoHit = resolveIsolatedReviveCommand(
    { g: { labels: { 'agent_panel.instance_dir': fakeInst, 'agent_panel.profile_id': 'p1' }, argv: '', fgArgv: '' } },
    'claude --resume id-x'
  );
  assert.equal(isoHit.isolated, true);
  assert.match(isoHit.cmd, /^bash '.*run-session\.sh'$/);
  const isoArgvHit = resolveIsolatedReviveCommand(
    { g: { labels: {}, argv: `bash ${fakeRunScript}`, fgArgv: '' } },
    'claude --resume id-x'
  );
  assert.equal(isoArgvHit.isolated, true);
  const preservedArgs = buildPreservedLabelArgs(
    { 'herdr.space': 'sp1', 'ovis.tab': 'leader' },
    { 'agent_panel.managed': 'true', 'agent_panel.instance_dir': fakeInst }
  );
  assert.ok(preservedArgs.includes(`agent_panel.instance_dir=${fakeInst}`));
  assert.ok(preservedArgs.includes('agent_panel.managed=true'));

  // Engines: CLAUDE_CONFIG_DIR env reading, codexProc liveness & sessions.mjs async / dead-code removal
  const { readProcEnvVar, lookupNativeIdByEngine, nativeProcessAlive } = await import(join(REPO, 'scripts', 'engines.mjs'));
  const fakeProc = join(TMP, 'fake-proc');
  const fakeIsoClaude = join(TMP, 'iso-claude-cfg');
  mkdirSync(join(fakeProc, '99999', 'fd'), { recursive: true });
  mkdirSync(join(fakeIsoClaude, 'sessions'), { recursive: true });
  writeFileSync(join(fakeProc, '99999', 'stat'), '99999 (claude) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0\n');
  writeFileSync(join(fakeProc, '99999', 'environ'), `HOME=/tmp\x00CLAUDE_CONFIG_DIR=${fakeIsoClaude}\x00`);
  writeFileSync(join(fakeIsoClaude, 'sessions', '99999.json'), JSON.stringify({ sessionId: 'iso-claude-sid-1', pid: 99999 }));
  assert.equal(readProcEnvVar(99999, 'CLAUDE_CONFIG_DIR', fakeProc), fakeIsoClaude);
  const claudeIsoLookup = lookupNativeIdByEngine('claude', { pid: 99999, procRoot: fakeProc });
  assert.equal(claudeIsoLookup.nativeId, 'iso-claude-sid-1');

  mkdirSync(join(fakeProc, '88888', 'fd'), { recursive: true });
  writeFileSync(join(fakeProc, '88888', 'stat'), '88888 (codex) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0\n');
  writeFileSync(join(fakeProc, '88888', 'cmdline'), 'codex\x00resume\x0011111111-2222-3333-4444-555555555555\x00');
  assert.equal(nativeProcessAlive('codex', '11111111-2222-3333-4444-555555555555', { procRoot: fakeProc }), true);
  assert.equal(nativeProcessAlive('codex', 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee', { procRoot: fakeProc }), false);

  const sessionsMod = await import(join(REPO, 'initializer', 'src', 'sessions.mjs'));
  assert.equal(typeof sessionsMod.hcLsAsync, 'function');
  assert.equal(sessionsMod.discoverClaude, undefined);
  assert.equal(sessionsMod.discoverCodex, undefined);
  assert.equal(sessionsMod.discoverAgy, undefined);

  // 11) Stage 016: Independent CodingHub Auth (admin/111111 scrypt + SSH/Web 10m one-time closed-by-default token + password change + dual Ovis whitelist sync; Stage 067 adds 11g first-device bootstrap)
  const mcAuthFile = join(TMP, 'ch-auth.json');
  const mcDevFile = join(TMP, 'ch-devices.json');
  // 11a. Auth file initialized with non-plaintext scrypt hash (never contains '111111') and closed token window
  const authRawTxt = readFileSync(mcAuthFile, 'utf8');
  assert.ok(!authRawTxt.includes('111111'), 'password must NEVER be stored in plaintext');
  assert.match(authRawTxt, /scrypt\$/);

  // 11b. Step 1: wrong password rejected; default admin/111111 accepted -> returns ch_pw_ok cookie (NOT full access!)
  const badPw = await httpReq('/_portal/api/auth/login-password', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: 'wrong' }),
  });
  assert.equal(badPw.status, 401);

  const okPw = await httpReq('/_portal/api/auth/login-password', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: '111111' }),
  });
  assert.equal(okPw.status, 200);
  assert.equal(okPw.json.tokenWindowOpen, false);
  const pwCookieHdr = Array.isArray(okPw.headers['set-cookie']) ? okPw.headers['set-cookie'][0] : okPw.headers['set-cookie'];
  const pwCookiePair = String(pwCookieHdr || '').split(';')[0];
  assert.match(pwCookiePair, /^ch_pw_ok=/);

  // Step 1 cookie alone MUST NOT access /_init/api/health
  const onlyPwTry = await httpReq('/_init/api/health', { headers: { Cookie: pwCookiePair } });
  assert.equal(onlyPwTry.status, 401);

  // 11c. Closed token window rejects any token
  const closedTokTry = await httpReq('/_portal/api/auth/verify-token', {
    method: 'POST',
    headers: { Cookie: pwCookiePair, 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: 'AAAA-BBBB-CCCC-DDDD' }),
  });
  assert.equal(closedTokTry.status, 403);
  assert.equal(closedTokTry.json.code, 'token_closed');

  // 11d. SSH CLI generates 10-min one-time token; verify-token consumes it -> permanently whitelisted + window immediately closes!
  const cliTokOut = spawnSync(process.execPath, [join(REPO, 'scripts', 'auth-cli.mjs'), 'token'], {
    env: { ...cleanEnv, CODINGHUB_AUTH_FILE: mcAuthFile, CODINGHUB_DEVICES_FILE: mcDevFile, OVIS_DEVICES_FILE: ovisDevFile },
    encoding: 'utf8',
  });
  assert.equal(cliTokOut.status, 0);
  const sshTokMatch = /([23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4})/.exec(cliTokOut.stdout);
  assert.ok(sshTokMatch, 'SSH CLI must output formatted pairing token');
  const sshToken = sshTokMatch[1];

  const verOk = await httpReq('/_portal/api/auth/verify-token', {
    method: 'POST',
    headers: { Cookie: pwCookiePair, 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: sshToken, label: 'Test-PC-Browser' }),
  });
  assert.equal(verOk.status, 200);
  assert.equal(verOk.json.whitelisted, true);
  assert.equal(verOk.json.ovisSyncedLive, true, 'must cleanly enroll live in Ovis without invalid header crash');
  const setCookies = Array.isArray(verOk.headers['set-cookie']) ? verOk.headers['set-cookie'] : [verOk.headers['set-cookie']];
  const mcDevCookie = setCookies.map((s) => String(s).split(';')[0]).find((s) => s.startsWith('ch_device='));
  assert.ok(mcDevCookie, 'must issue permanent ch_device cookie');

  // Token record MUST be gone immediately (re-using same token fails with token_closed)
  const reuseTokTry = await httpReq('/_portal/api/auth/verify-token', {
    method: 'POST',
    headers: { Cookie: pwCookiePair, 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: sshToken }),
  });
  assert.equal(reuseTokTry.status, 403);
  assert.equal(reuseTokTry.json.code, 'token_closed');

  // 11e. Whitelisted device now accesses /_init/api/health with zero password/token prompt, can generate web token & pair a 2nd device!
  const wlHealth = await httpReq('/_init/api/health', { headers: { Cookie: mcDevCookie } });
  assert.equal(wlHealth.status, 200);
  assert.equal(wlHealth.json.ok, true);

  const webGenTok = await httpReq('/_portal/api/auth/token/generate', {
    method: 'POST',
    headers: { Cookie: mcDevCookie, 'Content-Type': 'application/json' },
    body: '{}',
  });
  assert.equal(webGenTok.status, 200);
  assert.ok(webGenTok.json.token && webGenTok.json.ttlSeconds === 600);

  // Pair a 2nd browser using the WEB-generated one-time token (no SSH needed!)
  const verWebTok = await httpReq('/_portal/api/auth/verify-token', {
    method: 'POST',
    headers: { Cookie: pwCookiePair, 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: webGenTok.json.token, label: 'Web-Paired-Browser' }),
  });
  assert.equal(verWebTok.status, 200);
  assert.equal(verWebTok.json.whitelisted, true);

  // Generate another web token and verify manual close
  const webGenTok2 = await httpReq('/_portal/api/auth/token/generate', {
    method: 'POST',
    headers: { Cookie: mcDevCookie, 'Content-Type': 'application/json' },
    body: '{}',
  });
  assert.equal(webGenTok2.status, 200);

  const webCloseTok = await httpReq('/_portal/api/auth/token/close', {
    method: 'POST',
    headers: { Cookie: mcDevCookie, 'Content-Type': 'application/json' },
    body: '{}',
  });
  assert.equal(webCloseTok.status, 200);
  assert.equal(webCloseTok.json.wasOpen, true);

  const chPw = await httpReq('/_portal/api/auth/change-password', {
    method: 'POST',
    headers: { Cookie: mcDevCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ currentPassword: '111111', newPassword: 'MyNewStrongPassword!' }),
  });
  assert.equal(chPw.status, 200);
  assert.equal(chPw.json.isDefaultPassword, false);

  // Old password 111111 now fails, new password succeeds
  const oldPwTry = await httpReq('/_portal/api/auth/login-password', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: '111111' }),
  });
  assert.equal(oldPwTry.status, 401);
  const newPwTry = await httpReq('/_portal/api/auth/login-password', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: 'MyNewStrongPassword!' }),
  });
  assert.equal(newPwTry.status, 200);

  // 11f. Dual independent whitelist bidirectional sync: Ovis device synced into ch-devices.json & CodingHub device synced into ovis-devices.json
  const syncedMc = JSON.parse(readFileSync(mcDevFile, 'utf8'));
  const syncedOvis = JSON.parse(readFileSync(ovisDevFile, 'utf8'));
  assert.ok(syncedMc.devices.some((d) => d.label === 'Test-PC-Browser'));
  assert.ok(syncedMc.devices.some((d) => d.label === 'Web-Paired-Browser'), 'web-generated token paired device must be in whitelist');
  assert.ok(syncedMc.devices.some((d) => d.id === 'dev-01'), 'Ovis device must sync into CodingHub whitelist');
  assert.ok(syncedOvis.devices.some((d) => d.label === 'Test-PC-Browser'), 'CodingHub device must sync into Ovis whitelist');
  assert.ok(syncedOvis.devices.some((d) => d.label === 'Web-Paired-Browser'), 'web-paired device must sync into Ovis whitelist');

  // Even if Ovis devices.json is deleted, CodingHub independent whitelist still authenticates!
  const { rmSync } = await import('node:fs');
  rmSync(ovisDevFile, { force: true });
  const stillOkWithoutOvisFile = await httpReq('/_init/api/health', { headers: { Cookie: mcDevCookie } });
  assert.equal(stillOkWithoutOvisFile.status, 200);

  // 11g. Stage 067 / D-020: Docker-friendly first-device免SSH whitelist closed loop on a FULLY ISOLATED
  // portal instance: fresh auth2.json + devices2.json + INTENTIONALLY MISSING ovis2.json + dead mock Ovis
  // (reachable HTTP but always 404) + random free reserved port. Flow verified: first device direct pass →
  // ch_device cookie health → second device forced token two-step → revoke-all keeps bootstrap locked.
  deadOvisServer = http.createServer((req, res) => {
    res.writeHead(404, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ error: 'not found' }));
  });
  await new Promise((resolve) => deadOvisServer.listen(0, '127.0.0.1', resolve));
  const deadOvisPort = deadOvisServer.address().port;

  // Reserve a random free ephemeral port, then release it for the isolated server instance to bind
  const portReserve = net.createServer();
  await new Promise((resolve) => portReserve.listen(0, '127.0.0.1', resolve));
  const srv2Port = portReserve.address().port;
  await new Promise((resolve) => portReserve.close(resolve));

  const auth2File = join(TMP, 'auth2.json');
  const dev2File = join(TMP, 'devices2.json');
  const ovis2File = join(TMP, 'ovis2.json'); // deliberately NEVER created (missing Ovis file scenario)
  srv2Proc = spawn(
    process.execPath,
    [join(REPO, 'initializer', 'src', 'server.mjs')],
    {
      env: {
        ...cleanEnv,
        INITIALIZER_PORT: String(srv2Port),
        CODINGHUB_AUTH_FILE: auth2File,
        CODINGHUB_DEVICES_FILE: dev2File,
        OVIS_DEVICES_FILE: ovis2File,
        OVIS_ENV_FILE: join(TMP, 'ovis-env-missing-2'), // absent: no Ovis master token is ever read
        OVIS_URL: `http://127.0.0.1:${deadOvisPort}`,   // always 404: best-effort live enrollment fails cleanly
        CODINGHUB_PROJECTS_FILE: join(TMP, 'projects2.json'),
        AGENT_PANEL_UNIX_SOCKET: join(TMP, 'mock-agent-panel2.sock'),
        AGENT_PANEL_MANAGED: '0',
        INITIALIZER_ALLOWED_ROOTS: TMP,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    }
  );

  let srv2Ready = false;
  for (let i = 0; i < 40; i++) {
    try {
      const h = await httpReq('/_portal/health', { port: srv2Port });
      if (h.status === 200) { srv2Ready = true; break; }
    } catch { /* wait */ }
    await new Promise((r) => setTimeout(r, 120));
  }
  assert.equal(srv2Ready, true, 'isolated first-device portal instance failed to start');

  // ① Fresh install: status must offer first-device bootstrap (zero SSH token involved anywhere in 11g)
  const boot1 = await httpReq('/_portal/api/auth/status', { port: srv2Port });
  assert.equal(boot1.status, 200);
  assert.equal(boot1.json.authenticated, false);
  assert.equal(boot1.json.firstBootstrapAvailable, true, 'fresh install must report firstBootstrapAvailable=true');

  // ② First device: admin/111111 -> direct whitelist (step done + bootstrap), ch_device cookie, instant health 200
  const dev1Login = await httpReq('/_portal/api/auth/login-password', {
    port: srv2Port,
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: '111111', label: 'Docker-First-Device' }),
  });
  assert.equal(dev1Login.status, 200);
  assert.equal(dev1Login.json.step, 'done');
  assert.equal(dev1Login.json.whitelisted, true);
  assert.equal(dev1Login.json.bootstrap, true);
  assert.equal(dev1Login.json.username, 'admin');
  assert.equal(dev1Login.json.device.label, 'Docker-First-Device');
  const dev1SetCookies = Array.isArray(dev1Login.headers['set-cookie']) ? dev1Login.headers['set-cookie'] : [dev1Login.headers['set-cookie']];
  const dev1Cookie = dev1SetCookies.map((s) => String(s).split(';')[0]).find((c) => c.startsWith('ch_device='));
  assert.ok(dev1Cookie, 'first-device bootstrap must issue permanent ch_device cookie');
  const dev1Health = await httpReq('/_init/api/health', { port: srv2Port, headers: { Cookie: dev1Cookie } });
  assert.equal(dev1Health.status, 200);
  assert.equal(dev1Health.json.ok, true);
  // Claim must be persisted to disk synchronously (before any await) — permanent lock visible on disk already
  assert.equal(JSON.parse(readFileSync(auth2File, 'utf8')).firstDeviceClaimed, true, 'firstDeviceClaimed must be persisted synchronously');

  // ③ Second device: bootstrap closed -> password step only; first device generates the one-time token that completes pairing
  const boot2 = await httpReq('/_portal/api/auth/status', { port: srv2Port });
  assert.equal(boot2.json.firstBootstrapAvailable, false, 'later devices must never see firstBootstrapAvailable=true');
  const dev2Login = await httpReq('/_portal/api/auth/login-password', {
    port: srv2Port,
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: '111111' }),
  });
  assert.equal(dev2Login.status, 200);
  assert.equal(dev2Login.json.step, 'token_required', 'second device must be forced into the token step');
  const dev2PwCookie = String(Array.isArray(dev2Login.headers['set-cookie']) ? dev2Login.headers['set-cookie'][0] : dev2Login.headers['set-cookie']).split(';')[0];
  assert.match(dev2PwCookie, /^ch_pw_ok=/);
  // Password-step cookie alone must still NOT grant API access
  const pwOnlyHealth = await httpReq('/_init/api/health', { port: srv2Port, headers: { Cookie: dev2PwCookie } });
  assert.equal(pwOnlyHealth.status, 401);

  const firstDevTok = await httpReq('/_portal/api/auth/token/generate', {
    port: srv2Port,
    method: 'POST',
    headers: { Cookie: dev1Cookie, 'Content-Type': 'application/json' },
    body: '{}',
  });
  assert.equal(firstDevTok.status, 200);
  assert.ok(firstDevTok.json.token, 'whitelisted first device must generate a one-time token for the second device');
  const dev2Verify = await httpReq('/_portal/api/auth/verify-token', {
    port: srv2Port,
    method: 'POST',
    headers: { Cookie: dev2PwCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: firstDevTok.json.token, label: 'Docker-Second-Device' }),
  });
  assert.equal(dev2Verify.status, 200);
  assert.equal(dev2Verify.json.whitelisted, true);

  // ④ Revoke ALL devices: firstDeviceClaimed stays locked; bootstrap must NOT reopen; token still mandatory
  const dev1Id = dev1Login.json.device.id;
  const dev2Id = dev2Verify.json.device.id;
  assert.ok(dev1Id && dev2Id && dev1Id !== dev2Id, 'both devices must have distinct whitelist ids');
  // Revoke the second device first so the first device's cookie stays valid for the final self-revoke
  for (const id of [dev2Id, dev1Id]) {
    const rv = await httpReq('/_portal/api/auth/devices/revoke', {
      port: srv2Port,
      method: 'POST',
      headers: { Cookie: dev1Cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ id }),
    });
    assert.equal(rv.status, 200);
  }
  const afterRevoke = JSON.parse(readFileSync(dev2File, 'utf8'));
  assert.equal(afterRevoke.devices.length, 0, 'all devices must be revoked');
  assert.equal(afterRevoke.revoked.length, 2, 'both devices must leave revocation tombstones');
  assert.equal(JSON.parse(readFileSync(auth2File, 'utf8')).firstDeviceClaimed, true, 'firstDeviceClaimed must stay true after revoke-all');
  const boot3 = await httpReq('/_portal/api/auth/status', { port: srv2Port });
  assert.equal(boot3.json.firstBootstrapAvailable, false, 'revoke-all must NOT reopen first-device bootstrap');
  const dev3Login = await httpReq('/_portal/api/auth/login-password', {
    port: srv2Port,
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password: '111111' }),
  });
  assert.equal(dev3Login.status, 200);
  assert.equal(dev3Login.json.step, 'token_required', 'after revoke-all a new device must still require an SSH/web token');
  const revokedHealth = await httpReq('/_init/api/health', { port: srv2Port, headers: { Cookie: dev1Cookie } });
  assert.equal(revokedHealth.status, 401, 'revoked first-device cookie must be rejected');

  // 12) Stage 017: 3-panel portal (/_panel/* auth-gated proxy), agent-icons.js asset & portal HTML tabs
  const unauthPanel = await httpReq('/_panel/api/v1/health');
  assert.equal(unauthPanel.status, 401);

  const authPanel = await httpReq('/_panel/api/v1/health?foo=1', { headers: { Cookie: mcDevCookie } });
  assert.equal(authPanel.status, 200);
  assert.equal(authPanel.json.upstreamPath, '/api/v1/health?foo=1');
  assert.equal(authPanel.json.transport, 'unix');

  const iconsRes = await httpReq('/_init/agent-icons.js');
  assert.equal(iconsRes.status, 200);
  for (const agentKey of ['antigravity', 'claude', 'codex', 'zcode', 'gemini', 'copilot', 'grok', 'kimi', 'devin', 'muse', 'pi', 'omp']) {
    assert.ok(iconsRes.text.includes(`'${agentKey}'`), `agent-icons.js missing icon: ${agentKey}`);
  }

  const portalRes = await httpReq('/portal');
  assert.equal(portalRes.status, 200);
  assert.match(portalRes.text, /CodingHub/);
  assert.match(portalRes.text, /Ovis 工作台/);
  assert.match(portalRes.text, /项目配置面板/);
  assert.match(portalRes.text, /Agent 面板/);

  // 13) Toolbox self-sync protection guard: refuse --sync against toolbox repo or workspace root
  const selfSyncRepo = buildSyncPlan(REPO);
  assert.equal(selfSyncRepo.missing, true);
  assert.equal(selfSyncRepo.unsafeToolbox, true);
  assert.match(selfSyncRepo.reason, /工具箱/);
  const fakeWorkspaceRoot = join(TMP, 'fake-toolbox-ws');
  mkdirSync(join(fakeWorkspaceRoot, 'repo', 'initializer', 'src'), { recursive: true });
  writeFileSync(join(fakeWorkspaceRoot, 'repo', 'initializer', 'src', 'scaffold.mjs'), '// marker\n');
  const selfSyncWs = buildSyncPlan(fakeWorkspaceRoot);
  assert.equal(selfSyncWs.missing, true);
  assert.equal(selfSyncWs.unsafeToolbox, true);
  const cliSelfSync = spawnSync(
    process.execPath,
    [join(REPO, 'initializer', 'src', 'scaffold.mjs'), '--dir', REPO, '--sync'],
    { encoding: 'utf8' }
  );
  assert.equal(cliSelfSync.status, 3);
  assert.match(cliSelfSync.stderr, /工具箱/);

  // 14) Stage 018: findAgentPanelBinary priority (AGENT_PANEL_BIN > deployRoot/bin > monorepo target/release)
  const { findAgentPanelBinary } = await import(join(REPO, 'initializer', 'src', 'panel-proxy.mjs'));
  const fakeDeploy = join(TMP, 'panel-find-test');
  const devTargetBin = join(fakeDeploy, 'agent-panel', 'target', 'release', 'agent-panel');
  const bundledBin = join(fakeDeploy, 'bin', 'agent-panel');
  const envOverrideBin = join(TMP, 'env-override-agent-panel');
  mkdirSync(join(fakeDeploy, 'agent-panel', 'target', 'release'), { recursive: true });
  mkdirSync(join(fakeDeploy, 'bin'), { recursive: true });
  writeFileSync(devTargetBin, '#!/bin/sh\n');
  writeFileSync(envOverrideBin, '#!/bin/sh\n');
  const prevEnvBin = process.env.AGENT_PANEL_BIN;
  delete process.env.AGENT_PANEL_BIN;
  try {
    assert.equal(findAgentPanelBinary(fakeDeploy), devTargetBin);
    writeFileSync(bundledBin, '#!/bin/sh\n');
    assert.equal(findAgentPanelBinary(fakeDeploy), bundledBin);
    process.env.AGENT_PANEL_BIN = envOverrideBin;
    assert.equal(findAgentPanelBinary(fakeDeploy), envOverrideBin);
  } finally {
    if (prevEnvBin === undefined) delete process.env.AGENT_PANEL_BIN;
    else process.env.AGENT_PANEL_BIN = prevEnvBin;
  }

  // 15) Watchdog ghost-alert fix: stale blocked event row must NOT alert once machine state has bl:false & st:normal
  const staleProj = join(TMP, 'stale-blocked-proj');
  mkdirSync(join(staleProj, 'ledger'), { recursive: true });
  mkdirSync(join(staleProj, 'work', 'runtime'), { recursive: true });
  writeFileSync(join(staleProj, 'ledger', 'roster.md'), 'mode: S\n');
  writeFileSync(
    join(staleProj, 'work', 'runtime', 'watchdog.md'),
    [
      '# watchdog 账本',
      'state: normal',
      '<!-- machine',
      '{"members":{"agent":{"st":"normal","bl":false,"trustTried":false}}}',
      '-->',
      '## 事件（新在上）',
      '| 时间 | 事件 | 明细 |',
      '|---|---|---|',
      '| 2026-11-25 06:22 | agent blocked（权限框等人） | Finish setup |',
    ].join('\n') + '\n',
  );
  const regMod15 = await import(join(REPO, 'scripts', 'registry.mjs'));
  regMod15.registerProject(staleProj, { mode: 'S' }, projectsRegFile);
  const staleAlertsRes = await httpReq('/_init/api/alerts', {
    headers: { Cookie: mcDevCookie },
  });
  assert.equal(staleAlertsRes.status, 200);
  assert.equal(
    staleAlertsRes.json.alerts.some((a) => a.project === 'stale-blocked-proj'),
    false,
    'stale blocked event with bl:false must not raise ghost alert',
  );
  // Flip bl:true -> alert must immediately appear
  writeFileSync(
    join(staleProj, 'work', 'runtime', 'watchdog.md'),
    readFileSync(join(staleProj, 'work', 'runtime', 'watchdog.md'), 'utf8').replace('"bl":false', '"bl":true'),
  );
  const liveBlockedAlertsRes = await httpReq('/_init/api/alerts', {
    headers: { Cookie: mcDevCookie },
  });
  assert.equal(liveBlockedAlertsRes.status, 200);
  assert.equal(
    liveBlockedAlertsRes.json.alerts.some((a) => a.project === 'stale-blocked-proj'),
    true,
    'active blocked state with bl:true must still raise alert',
  );
  regMod15.unregisterProject(staleProj, projectsRegFile);
} finally {
  srvProc.kill('SIGTERM');
  if (srv2Proc) srv2Proc.kill('SIGTERM');
  mockPanelServer.close();
  mockOvisServer.close();
  if (deadOvisServer) deadOvisServer.close();
}
EOF

# 16. Stage 033 / D-015: agy shim, install.sh PATH wiring & uninstall.sh clean removal
FAKE_AGY_DIR="$TMP/fakeagy"
SECOND_HOME="$TMP/home-secondary"
DEPLOYED_SHIMS="$TMP/home/.local/share/codinghub/shims"
TEST_BASHRC="$TMP/home/.bashrc"
TEST_PROFILE="$TMP/home/.profile"
mkdir -p "$FAKE_AGY_DIR" "$SECOND_HOME" "$TMP/home/.agent-panel"
cat > "$FAKE_AGY_DIR/agy" <<'EOF'
#!/usr/bin/env bash
printf 'HOME=%s\n' "$HOME"
printf 'FORCE_FILE=%s\n' "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-}"
printf 'DBUS=%s\n' "${DBUS_SESSION_BUS_ADDRESS-}"
printf 'AUTO_UPDATE=%s\n' "${AGY_CLI_DISABLE_AUTO_UPDATE-}"
printf 'ARGS=%s\n' "$*"
EOF
chmod +x "$FAKE_AGY_DIR/agy"

# 16a. Fresh reinstall (payload was removed by test 5) writes shim, unit PATH
# line (shims BEFORE $HOME/.local/bin) and idempotent rc PATH blocks.
cat > "$TEST_BASHRC" <<'EOF'
# user-bashrc-marker-line
export EDITOR=vim
EOF
cat > "$TEST_PROFILE" <<'EOF'
# user-profile-marker-line
export LESS=-R
EOF
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  TEST_APT_LOG="$APT_LOG" CODINGHUB_SKIP_SYSTEMD=1 \
  bash "$TMP/bundle/install.sh" --no-apt --skip-runtime-checks --autostart=systemd --port=17320 >/dev/null
test -x "$DEPLOYED_SHIMS/agy"
grep -qF "Environment=PATH=$DEPLOYED_SHIMS:$TMP/home/.local/bin:/usr/local/bin:/usr/bin:/bin" \
  "$TMP/home/.config/systemd/user/codinghub.service"
test "$(grep -cF '# >>> codinghub agy shim >>>' "$TEST_BASHRC")" -eq 1
test "$(grep -cF '# >>> codinghub agy shim >>>' "$TEST_PROFILE")" -eq 1
grep -qF "export PATH=\"$DEPLOYED_SHIMS:\$PATH\"" "$TEST_BASHRC"
grep -qF "export PATH=\"$DEPLOYED_SHIMS:\$PATH\"" "$TEST_PROFILE"
grep -qF '# user-bashrc-marker-line' "$TEST_BASHRC"
grep -qF 'export EDITOR=vim' "$TEST_BASHRC"
grep -qF '# user-profile-marker-line' "$TEST_PROFILE"
grep -qF 'export LESS=-R' "$TEST_PROFILE"
# Idempotent: a second install run must NOT duplicate the rc block.
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  TEST_APT_LOG="$APT_LOG" CODINGHUB_SKIP_SYSTEMD=1 \
  bash "$TMP/bundle/install.sh" --no-apt --skip-runtime-checks --autostart=systemd --port=17320 >/dev/null
test "$(grep -cF '# >>> codinghub agy shim >>>' "$TEST_BASHRC")" -eq 1
test "$(grep -cF '# >>> codinghub agy shim >>>' "$TEST_PROFILE")" -eq 1
grep -qF 'export EDITOR=vim' "$TEST_BASHRC"
grep -qF 'export LESS=-R' "$TEST_PROFILE"

# Run the INSTALLED shim with the shims dir FIRST on PATH: the shim must skip
# itself (recursion guard) and resolve the fake `agy`. The three switch vars are
# pinned EMPTY so pass-through assertions are deterministic regardless of the
# outer test environment (the shim must leave them untouched in pass-through).
run_installed_shim() {
  HOME="$TMP/home" DBUS_SESSION_BUS_ADDRESS= AGY_CLI_DISABLE_AUTO_UPDATE= AGY_CLI_FORCE_FILE_TOKEN_STORAGE= \
    PATH="$DEPLOYED_SHIMS:$FAKE_AGY_DIR:$TMP/sysbin" "$DEPLOYED_SHIMS/agy" "$@"
}

# 16b. Scenario 1: no pointer file -> plain pass-through with main HOME.
rm -f "$TMP/home/.agent-panel/antigravity-default-home"
shim_out="$(run_installed_shim --flag v1)"
echo "$shim_out" | grep -qFx "HOME=$TMP/home"
echo "$shim_out" | grep -qFx 'FORCE_FILE='
echo "$shim_out" | grep -qFx 'DBUS='
echo "$shim_out" | grep -qFx 'AUTO_UPDATE='
echo "$shim_out" | grep -qFx 'ARGS=--flag v1'

# 16c. Scenario 2: pointer to secondary account (with surrounding whitespace
# to prove trimming) -> HOME switched + forced file token vars.
printf '  %s  \n\n' "$SECOND_HOME" > "$TMP/home/.agent-panel/antigravity-default-home"
shim_out="$(run_installed_shim serve --port 99)"
echo "$shim_out" | grep -qFx "HOME=$SECOND_HOME"
echo "$shim_out" | grep -qFx 'FORCE_FILE=1'
echo "$shim_out" | grep -qFx 'DBUS=disabled:'
echo "$shim_out" | grep -qFx 'AUTO_UPDATE=true'
echo "$shim_out" | grep -qFx 'ARGS=serve --port 99'

# 16d. Scenario 3: AGY_SHIM_BYPASS=1 forces pass-through even with valid pointer.
shim_out="$(HOME="$TMP/home" AGY_SHIM_BYPASS=1 DBUS_SESSION_BUS_ADDRESS= AGY_CLI_DISABLE_AUTO_UPDATE= AGY_CLI_FORCE_FILE_TOKEN_STORAGE= \
  PATH="$DEPLOYED_SHIMS:$FAKE_AGY_DIR:$TMP/sysbin" "$DEPLOYED_SHIMS/agy")"
echo "$shim_out" | grep -qFx "HOME=$TMP/home"
echo "$shim_out" | grep -qFx 'FORCE_FILE='
echo "$shim_out" | grep -qFx 'DBUS='

# 16e. Scenario 4: pointer (via AGENT_PANEL_DATA_DIR override) naming a
# nonexistent directory -> safe degraded pass-through with main HOME.
ALT_PANEL_DIR="$TMP/alt-agent-panel"
mkdir -p "$ALT_PANEL_DIR"
printf '%s\n' "$TMP/does-not-exist-home" > "$ALT_PANEL_DIR/antigravity-default-home"
shim_out="$(HOME="$TMP/home" AGENT_PANEL_DATA_DIR="$ALT_PANEL_DIR" DBUS_SESSION_BUS_ADDRESS= AGY_CLI_DISABLE_AUTO_UPDATE= AGY_CLI_FORCE_FILE_TOKEN_STORAGE= \
  PATH="$DEPLOYED_SHIMS:$FAKE_AGY_DIR:$TMP/sysbin" "$DEPLOYED_SHIMS/agy")"
echo "$shim_out" | grep -qFx "HOME=$TMP/home"
echo "$shim_out" | grep -qFx 'FORCE_FILE='

# 16f. Scenario 5: uninstall removes rc blocks cleanly, keeps user lines.
HOME="$TMP/home" PATH="$TMP/mockbin:$TMP/sysbin" CODINGHUB_PREFIX="$TMP/home/.local" \
  CODINGHUB_SKIP_SYSTEMD=1 bash "$TMP/bundle/uninstall.sh" --yes >/dev/null
test "$(grep -cF '# >>> codinghub agy shim >>>' "$TEST_BASHRC")" -eq 0
test "$(grep -cF '# codinghub agy shim' "$TEST_BASHRC")" -eq 0
test "$(grep -cF '# codinghub agy shim' "$TEST_PROFILE")" -eq 0
grep -qF '# user-bashrc-marker-line' "$TEST_BASHRC"
grep -qF 'export EDITOR=vim' "$TEST_BASHRC"
grep -qF '# user-profile-marker-line' "$TEST_PROFILE"
grep -qF 'export LESS=-R' "$TEST_PROFILE"
test ! -d "$DEPLOYED_SHIMS"

# 16g/16h. Stage 035: shim whitelisted .codinghub-env parsing — legal value
# pass-through and malicious-payload rejection. 16f removed the shims dir, so
# redeploy the exact bundle copy (same install -m 0755 as install.sh) to keep
# exercising the installed shim path.
mkdir -p "$DEPLOYED_SHIMS"
install -m 0755 "$TMP/bundle/scripts/agy-shim.sh" "$DEPLOYED_SHIMS/agy"

# Extended fake agy that also reports the override var, any EVIL var and PATH,
# so the assertions below prove exactly what the real CLI would receive.
FAKE_AGY2_DIR="$TMP/fakeagy-env"
mkdir -p "$FAKE_AGY2_DIR"
cat > "$FAKE_AGY2_DIR/agy" <<'EOF'
#!/usr/bin/env bash
printf 'HOME=%s\n' "$HOME"
printf 'FORCE_FILE=%s\n' "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-}"
printf 'DBUS=%s\n' "${DBUS_SESSION_BUS_ADDRESS-}"
printf 'AUTO_UPDATE=%s\n' "${AGY_CLI_DISABLE_AUTO_UPDATE-}"
printf 'ARGS=%s\n' "$*"
printf 'OVERRIDE=%s\n' "${AGY_CLI_AUTO_COMPACT_OVERRIDE-}"
printf 'EVIL=%s\n' "${EVIL-}"
printf 'PATH=%s\n' "$PATH"
EOF
chmod +x "$FAKE_AGY2_DIR/agy"

MAIN_ENV_FILE="$TMP/home/.gemini/antigravity-cli/.codinghub-env"
SECOND_ENV_FILE="$SECOND_HOME/.gemini/antigravity-cli/.codinghub-env"
mkdir -p "$TMP/home/.gemini/antigravity-cli" "$SECOND_HOME/.gemini/antigravity-cli" "$TMP/home/.agent-panel"
SHIM_16H_LOG="$TMP/shim-16h-outputs.log"
: > "$SHIM_16H_LOG"

# Caller AGY_CLI_AUTO_COMPACT_OVERRIDE pinned per call ("" = caller did not set it).
run_installed_shim_16() {
  HOME="$TMP/home" DBUS_SESSION_BUS_ADDRESS= AGY_CLI_DISABLE_AUTO_UPDATE= AGY_CLI_FORCE_FILE_TOKEN_STORAGE= \
    AGY_CLI_AUTO_COMPACT_OVERRIDE="${1-}" \
    PATH="$DEPLOYED_SHIMS:$FAKE_AGY2_DIR:$TMP/sysbin" "$DEPLOYED_SHIMS/agy" "${@:2}"
}

# 16g-1. Secondary-account path: pointer names SECOND_HOME and the env file
# lives under the secondary HOME; shim switches HOME and picks up the value.
printf '  %s  \n\n' "$SECOND_HOME" > "$TMP/home/.agent-panel/antigravity-default-home"
printf 'AGY_CLI_AUTO_COMPACT_OVERRIDE=600K\n' > "$SECOND_ENV_FILE"
shim_out="$(run_installed_shim_16 '' serve --port 7)"
echo "$shim_out" | grep -qFx "HOME=$SECOND_HOME"
echo "$shim_out" | grep -qFx 'FORCE_FILE=1'
echo "$shim_out" | grep -qFx 'DBUS=disabled:'
echo "$shim_out" | grep -qFx 'AUTO_UPDATE=true'
echo "$shim_out" | grep -qFx 'OVERRIDE=600K'
echo "$shim_out" | grep -qFx 'EVIL='
echo "$shim_out" | grep -qFx 'ARGS=serve --port 7'

# 16g-2. Main-account path: no pointer file, env file in the caller HOME.
rm -f "$TMP/home/.agent-panel/antigravity-default-home"
printf 'AGY_CLI_AUTO_COMPACT_OVERRIDE=200000\n' > "$MAIN_ENV_FILE"
shim_out="$(run_installed_shim_16 '')"
echo "$shim_out" | grep -qFx "HOME=$TMP/home"
echo "$shim_out" | grep -qFx 'FORCE_FILE='
echo "$shim_out" | grep -qFx 'OVERRIDE=200000'
echo "$shim_out" | grep -qFx 'EVIL='

# 16g-3/4. Decimal and percent legal values pass through verbatim.
printf 'AGY_CLI_AUTO_COMPACT_OVERRIDE=1.5M\n' > "$MAIN_ENV_FILE"
shim_out="$(run_installed_shim_16 '')"
echo "$shim_out" | grep -qFx 'OVERRIDE=1.5M'
printf 'AGY_CLI_AUTO_COMPACT_OVERRIDE=25%%\n' > "$MAIN_ENV_FILE"
shim_out="$(run_installed_shim_16 '')"
echo "$shim_out" | grep -qFx 'OVERRIDE=25%'

# 16h. Malicious payloads: nothing exported, nothing executed — the override
# var the real CLI receives stays EMPTY and EVIL/PATH stay unpolluted.
shim_16h_case() { # fixture bytes on stdin; label in $1
  local label="$1"
  cat > "$MAIN_ENV_FILE"
  shim_out="$(run_installed_shim_16 '')"
  echo "$shim_out" >> "$SHIM_16H_LOG"
  echo "$shim_out" | grep -qFx 'OVERRIDE=' || { echo "16h[$label] OVERRIDE leaked" >&2; exit 1; }
  echo "$shim_out" | grep -qFx 'EVIL=' || { echo "16h[$label] EVIL leaked" >&2; exit 1; }
}
shim_16h_case 'semicolon-payload' <<'EOF'
AGY_CLI_AUTO_COMPACT_OVERRIDE=600K; rm -rf /tmp/x
EOF
shim_16h_case 'cmdsub-payload' <<'EOF'
AGY_CLI_AUTO_COMPACT_OVERRIDE=$(id)
EOF
shim_16h_case 'backtick-payload' <<'EOF'
AGY_CLI_AUTO_COMPACT_OVERRIDE=`id`
EOF
# Multi-line injection: a valid-looking assignment line followed by a second
# hostile line must poison the whole file (nothing exported, nothing run).
shim_16h_case 'multiline-injection' <<'EOF'
AGY_CLI_AUTO_COMPACT_OVERRIDE=600K
export EVIL=1
EOF
# Invalid value on the matching line plus a PATH-poisoning second line.
shim_16h_case 'invalid-value-path-injection' <<'EOF'
AGY_CLI_AUTO_COMPACT_OVERRIDE=x
PATH=/tmp/evil
EOF
echo "$shim_out" | grep -qFx "PATH=$DEPLOYED_SHIMS:$FAKE_AGY2_DIR:$TMP/sysbin"

# 16h-6. Caller-set value always wins: the file's 600K must NOT override 999K.
printf 'AGY_CLI_AUTO_COMPACT_OVERRIDE=600K\n' > "$MAIN_ENV_FILE"
shim_out="$(run_installed_shim_16 '999K')"
echo "$shim_out" | grep -qFx 'OVERRIDE=999K'

# Aggregate: across every 16h run the fake agy never saw a non-empty EVIL and
# the temp HOME environment carried no PATH/EVIL pollution whatsoever.
! grep -q '^EVIL=.' "$SHIM_16H_LOG"
! grep -q '/tmp/evil' "$SHIM_16H_LOG"

echo "ALL CODINGHUB INSTALL/UNINSTALL TESTS PASSED"
