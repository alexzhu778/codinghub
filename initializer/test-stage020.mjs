#!/usr/bin/env node
/**
 * 阶段 020（D-013）综合单测与端到端集成测试：
 * - T061: agy-proxy.mjs 纯 JSONL 增量扫描 / 分页 / rewind 剪枝 / ETag 304 / tool-output (2 MiB 截断) /
 *         search / 混合 summary / Fail-safe 回退 / 真实 >64 MiB 会话纯 JSONL 无 .db 读取验证
 * - T062: :7320 信号源分流（Android X-Requested-With / iOS ch_native_app=1 Cookie / 浏览器 portal.html）
 * - T063: POST /_portal/api/pane/keys 鉴权 / CSRF / Content-Type / 键名白名单 / steer 引擎映射
 * - T129/I-046: agy 进程独占 log/cli-*.log 尾扫零盲区（extractLatestConversationUuidFromLogFile /
 *         agyStoreFromHeldLogFd / resolveAgyStoreForPane 五级优先级：尾扫覆盖纯新建与 /resume 切换）
 */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import {
  appendFileSync,
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import http from 'node:http';
import { homedir, tmpdir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  agyStoreFromHeldLogFd,
  agyStoreFromLocks,
  createAgyProxy,
  extractLatestConversationUuidFromLogFile,
  HistoryChanged,
  readAgyConversationPage,
  readAgyToolOutput,
  resetAgyProxyCaches,
  resolveAgyStoreForPane,
  searchAgyConversation,
  searchPattern,
  summaryOfTurns,
  TOOL_OUTPUT_EXPAND_CHARS,
} from './src/agy-proxy.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const tmpRoot = mkdtempSync(join(tmpdir(), 'codinghub-s020-test-'));

function stepLine(obj) {
  return `${JSON.stringify(obj)}\n`;
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function listenServer(server) {
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve(addr.port);
    });
  });
}

function httpReq(port, { method = 'GET', path = '/', headers = {}, body = null } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ hostname: '127.0.0.1', port, method, path, headers }, (res) => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', (c) => { data += c; });
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: data }));
    });
    req.on('error', reject);
    if (body !== null) req.write(body);
    req.end();
  });
}

async function waitForHealth(port, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await httpReq(port, { path: '/_portal/health' });
      if (r.status === 200) return;
    } catch { /* retry */ }
    await new Promise((r) => setTimeout(r, 120));
  }
  throw new Error(`portal server on ${port} did not become healthy in time`);
}

async function run() {
  console.log('==> [1/5] T061 纯 JSONL 扫描 / 分页 / rewind / tool-output / search / summary 单测...');
  resetAgyProxyCaches();

  // 1a. agyStoreFromLocks
  const agyRoot = join(tmpRoot, 'agy-home');
  const presDir = join(agyRoot, 'presence');
  const uuid = '11111111-2222-3333-4444-555555555555';
  mkdirSync(presDir, { recursive: true });
  const lockPath = join(presDir, `${uuid}.lock`);
  writeFileSync(lockPath, '');
  const store = agyStoreFromLocks(['/dev/null', lockPath, '/tmp/other']);
  assert.ok(store, 'single presence lock should resolve');
  assert.equal(store.session, uuid);
  assert.equal(
    store.path,
    join(agyRoot, 'brain', uuid, '.system_generated', 'logs', 'transcript_full.jsonl')
  );
  // Two locks -> ambiguous -> null
  const lockPath2 = join(presDir, 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.lock');
  writeFileSync(lockPath2, '');
  assert.equal(agyStoreFromLocks([lockPath, lockPath2]), null, 'multiple locks must return null');

  // 1b. Synthetic multi-turn JSONL (62 turns + long tool outputs + rewind + pending step)
  const logFile = join(tmpRoot, 'synthetic_transcript.jsonl');
  const lines = [];
  let idx = 0;
  for (let t = 0; t < 62; t++) {
    const ts = new Date(Date.UTC(2026, 10, 25, 0, t, 0)).toISOString();
    const userContent =
      t === 61
        ? `<USER_REQUEST>\n请帮我检查 /my-skill 参数 ${t}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-25\n\nThe user has mentioned some items in the form @[ITEM]. Here is extra information about the items that were mentioned by the user, in the order that they appear:\n\n/my-skill is a [Slash Command]:\n<SKILL>The user has explicitly invoked the (my-skill) skill.\n</ADDITIONAL_METADATA>`
        : t === 60
          ? `<hc from="leader">同步进度 ${t}</hc>`
          : `<USER_REQUEST>\n第 ${t} 轮测试消息 keyword_alpha_${String(t).padStart(3, '0')}\n</USER_REQUEST><ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>`;
    lines.push(stepLine({ step_index: idx++, type: 'USER_INPUT', status: 'DONE', created_at: ts, content: userContent }));
    lines.push(
      stepLine({
        step_index: idx++,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: ts,
        content: t === 61 ? '# 已完成最终答复 [结论OK](https://example.com/ok)' : `回复第 ${t} 轮内容`,
        tool_calls:
          t === 59
            ? [{ name: 'read_file', args: { Path: '/tmp/skills/demo-skill/SKILL.md' } }]
            : [],
      })
    );
    if (t === 58) {
      // > 4000 chars tool output for trimOutput + output_ref
      lines.push(
        stepLine({
          step_index: idx++,
          type: 'GENERIC',
          status: 'DONE',
          created_at: ts,
          content: 'A'.repeat(5000) + 'TAIL_MARKER_58',
        })
      );
    }
    if (t === 59) {
      // > 2,000,000 chars tool output for 2 MiB expansion trim test
      lines.push(
        stepLine({
          step_index: idx++,
          type: 'GENERIC',
          status: 'DONE',
          created_at: ts,
          content: 'B'.repeat(TOOL_OUTPUT_EXPAND_CHARS + 500),
        })
      );
    }
  }
  // Trailing unfinished step must stay hidden
  lines.push(stepLine({ step_index: idx, type: 'PLANNER_RESPONSE', status: 'RUNNING', content: 'partial...' }));
  writeFileSync(logFile, lines.join(''));

  const page1 = readAgyConversationPage(logFile, { prompts: 20 });
  assert.equal(page1.source, 'agy-transcript');
  assert.equal(page1.activity, 'idle');
  assert.ok(page1.cursor, '62 prompts with prompts=20 must return non-null cursor');
  assert.ok(page1.transcript_bytes > 0);
  // Check trailing unfinished step hidden
  assert.ok(!JSON.stringify(page1.turns).includes('partial...'), 'RUNNING trailing step must not appear');
  // Check hc notice & skill extraction
  const hasNotice = page1.turns.some((t) => t.parts.some((p) => p.kind === 'notice' && p.source === 'peer:leader'));
  assert.ok(hasNotice, 'hc from=leader must convert to notice part');
  const hasInvokedSkill = page1.turns.some((t) => t.parts.some((p) => p.kind === 'skill' && p.skill?.name === 'my-skill'));
  assert.ok(hasInvokedSkill, 'agy slash command skill must be extracted');
  const hasReadSkill = page1.turns.some((t) => t.parts.some((p) => p.kind === 'tool' && p.skill?.name === 'demo-skill'));
  assert.ok(hasReadSkill, 'read_file SKILL.md must attach skill metadata');

  // Check tool-output expansion (4000 preview -> full & 2 MiB trim)
  const toolParts = page1.turns.flatMap((t) => t.parts).filter((p) => p.kind === 'tool' && p.output_ref);
  assert.equal(toolParts.length, 2, 'two large GENERIC outputs should produce output_ref');
  const out58 = readAgyToolOutput(logFile, toolParts[0].output_ref);
  assert.ok(out58 && out58.endsWith('TAIL_MARKER_58') && out58.length === 5014, '5KB tool output must expand cleanly');
  const out59 = readAgyToolOutput(logFile, toolParts[1].output_ref);
  assert.ok(out59 && out59.endsWith('\n… trimmed'), '>2M tool output must trim');
  assert.equal(out59.length, TOOL_OUTPUT_EXPAND_CHARS + '\n… trimmed'.length);
  assert.equal(readAgyToolOutput(logFile, 'agy:invalid'), null);

  // Walk all pages backward with before cursor
  let allUserCount = page1.turns.filter((t) => t.role === 'user').length;
  let cur = page1.cursor;
  let pageCount = 1;
  while (cur) {
    const older = readAgyConversationPage(logFile, { before: cur, prompts: 20 });
    assert.equal(older.history_id, page1.history_id);
    assert.equal(older.transcript_bytes, undefined, 'before page omits transcript_bytes');
    allUserCount += older.turns.filter((t) => t.role === 'user').length;
    cur = older.cursor;
    pageCount++;
    assert.ok(pageCount <= 10, 'pagination must terminate');
  }
  assert.equal(allUserCount, 62, 'walking all pages must yield exact 62 user prompts');

  // Search across pages
  const sRes = searchAgyConversation(logFile, searchPattern('keyword_alpha_003'));
  assert.equal(sRes.matches.length, 1);
  assert.equal(sRes.matches[0].role, 'user');
  assert.ok(sRes.matches[0].match.includes('keyword_alpha_003'));

  // Summary
  const sum = summaryOfTurns(page1.turns);
  assert.ok(sum && sum.role === 'assistant' && sum.text.includes('已完成最终答复 结论OK'));
  assert.ok(sum.asked_at, 'asked_at should be populated');

  // Rewind pruning: append lower step_index -> trims popped tail & changes history_id
  const oldHistoryId = page1.history_id;
  const oldCursor = page1.cursor;
  appendFileSync(
    logFile,
    stepLine({
      step_index: 120,
      type: 'USER_INPUT',
      status: 'DONE',
      created_at: '2026-11-25T05:00:00Z',
      content: 'REWIND_NEW_BRANCH_PROMPT',
    }) +
      stepLine({
        step_index: 121,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: '2026-11-25T05:00:01Z',
        content: 'REWIND_NEW_ANSWER',
      })
  );
  const afterRewind = readAgyConversationPage(logFile, { prompts: 5 });
  assert.notEqual(afterRewind.history_id, oldHistoryId, 'rewind must rotate history_id');
  assert.ok(JSON.stringify(afterRewind.turns).includes('REWIND_NEW_ANSWER'));
  assert.ok(!JSON.stringify(afterRewind.turns).includes('已完成最终答复'), 'rewound steps must be pruned');
  assert.throws(
    () => readAgyConversationPage(logFile, { before: oldCursor, prompts: 5 }),
    HistoryChanged,
    'stale cursor after rewind must throw HistoryChanged'
  );

  console.log('==> [2/5] T061 真实 >64 MiB 数据库对应 transcript_full.jsonl 无 .db 读取验证...');
  const realJsonl = join(
    homedir(),
    '.gemini',
    'antigravity-cli',
    'brain',
    '54b4c77b-6abe-40d3-8226-658c3fd24b2d',
    '.system_generated',
    'logs',
    'transcript_full.jsonl'
  );
  if (existsSync(realJsonl)) {
    // Copy ONLY the jsonl into tmpRoot (ZERO .db file anywhere near it!)
    const isolatedCopy = join(tmpRoot, 'real_54b4c77b_only.jsonl');
    copyFileSync(realJsonl, isolatedCopy);
    const t0 = performance.now();
    const pLatest = readAgyConversationPage(isolatedCopy, { prompts: 50 });
    const dt = (performance.now() - t0).toFixed(1);
    assert.equal(pLatest.source, 'agy-transcript');
    assert.ok(pLatest.turns.length > 0, 'real 10.88MB transcript must parse turns without any .db');
    let totalTurns = pLatest.turns.length;
    let c = pLatest.cursor;
    let pagesWalked = 1;
    while (c) {
      const p = readAgyConversationPage(isolatedCopy, { before: c, prompts: 50 });
      totalTurns += p.turns.length;
      c = p.cursor;
      pagesWalked++;
    }
    console.log(`    ✓ 真实 10.88 MB JSONL（零 .db）首扫+最新页 ${dt} ms，共 ${pagesWalked} 页 / ${totalTurns} turns`);
  } else {
    console.log('    (跳过本机真实会话 fixture：路径不存在)');
  }

  console.log('==> [3/5] T061 agyProxy HTTP 层（ETag 304 / tool-output / search / 混合 summary / Fail-safe）...');
  const mockOvisUpstream = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://127.0.0.1');
    if (u.pathname === '/api/pane/summary') {
      const ids = u.searchParams.getAll('pane_id');
      const summaries = {};
      for (const id of ids) {
        summaries[id] = { role: 'assistant', text: `UPSTREAM_SUMMARY_${id}`, at: '2026-11-25T00:00:00Z', asked_at: null };
      }
      res.writeHead(200, { 'Content-Type': 'application/json' });
      return res.end(JSON.stringify({ server_time: '2026-11-25T01:00:00Z', summaries }));
    }
    res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end(`MOCK_OVIS:${u.pathname}${u.search}`);
  });
  const upstreamPort = await listenServer(mockOvisUpstream);

  const proxy = createAgyProxy({
    resolveStore: async (paneId) => {
      if (paneId === 't_agy') return { path: logFile, session: uuid, pid: process.pid, started: 'test' };
      return null; // t_claude / t_empty -> Fail-safe upstream
    },
    fetchUpstreamJson: async (_req, targetPath) => {
      const r = await httpReq(upstreamPort, { path: targetPath });
      return { status: r.status, json: JSON.parse(r.body) };
    },
  });

  const agyHttpSrv = http.createServer(async (req, res) => {
    const u = new URL(req.url, 'http://127.0.0.1');
    const handled = await proxy.tryHandle(req, res, u);
    if (!handled) {
      res.writeHead(200, { 'Content-Type': 'text/plain' });
      res.end('FALLBACK_TO_OVIS');
    }
  });
  const agyHttpPort = await listenServer(agyHttpSrv);

  // Conversation + ETag 304
  const rConv = await httpReq(agyHttpPort, { path: '/api/pane/conversation?pane_id=t_agy&prompts=5' });
  assert.equal(rConv.status, 200);
  assert.equal(rConv.headers['x-codinghub-agy-proxy'], 'jsonl');
  assert.ok(rConv.headers.etag?.startsWith('W/"'));
  const r304 = await httpReq(agyHttpPort, {
    path: '/api/pane/conversation?pane_id=t_agy&prompts=5',
    headers: { 'If-None-Match': rConv.headers.etag },
  });
  assert.equal(r304.status, 304);
  assert.equal(r304.body, '');

  // Mixed summary (t_agy local + t_claude upstream)
  const rSum = await httpReq(agyHttpPort, { path: '/api/pane/summary?pane_id=t_agy&pane_id=t_claude' });
  assert.equal(rSum.status, 200);
  const sumJson = JSON.parse(rSum.body);
  assert.equal(sumJson.summaries.t_agy.text, 'REWIND_NEW_ANSWER');
  assert.equal(sumJson.summaries.t_claude.text, 'UPSTREAM_SUMMARY_t_claude');

  // Non-agy & empty agy Fail-safe fallback
  const rFallback = await httpReq(agyHttpPort, { path: '/api/pane/conversation?pane_id=t_claude' });
  assert.equal(rFallback.body, 'FALLBACK_TO_OVIS');

  // Search HTTP
  const rSearch = await httpReq(agyHttpPort, { path: '/api/pane/conversation/search?pane_id=t_agy&q=REWIND_NEW_ANSWER' });
  assert.equal(rSearch.status, 200);
  assert.equal(JSON.parse(rSearch.body).matches.length, 1);

  agyHttpSrv.close();

  console.log('==> [4/5] T062 信号源分流 & T063 POST /_portal/api/pane/keys 真实 server.mjs 集成测试...');
  // Fake hc binary logging all `hc keys` calls and answering `hc get` for agy/codex/claude
  const fakeHcLog = join(tmpRoot, 'fake-hc.log');
  const fakeHcBin = join(tmpRoot, 'fake-hc.sh');
  writeFileSync(
    fakeHcBin,
    `#!/usr/bin/env bash
set -euo pipefail
cmd="\${1:-}"
term="\${2:-}"
if [[ "$cmd" == "get" ]]; then
  case "$term" in
    t_agy)
      echo '{"address":"t_agy","state":"live","agent":"antigravity","foreground":{"name":"agy","pid":99999,"argv":["agy"]}}'
      exit 0
      ;;
    t_codex)
      echo '{"address":"t_codex","state":"live","agent":"codex","foreground":{"name":"codex","pid":99998,"argv":["codex"]}}'
      exit 0
      ;;
    t_claude)
      echo '{"address":"t_claude","state":"live","agent":"claude","foreground":{"name":"claude","pid":99997,"argv":["claude"]}}'
      exit 0
      ;;
    t_bash)
      echo '{"address":"t_bash","state":"live","agent":"bash","foreground":{"name":"bash","pid":99996,"argv":["/bin/bash"]}}'
      exit 0
      ;;
    *)
      echo '{"error":{"message":"not_found"}}'
      exit 1
      ;;
  esac
elif [[ "$cmd" == "keys" ]]; then
  echo "$*" >> ${JSON.stringify(fakeHcLog)}
  exit 0
elif [[ "$cmd" == "ls" ]]; then
  echo '{"terminals":[]}'
  exit 0
fi
exit 0
`
  );
  chmodSync(fakeHcBin, 0o755);

  // Pick a free ephemeral port for real server.mjs
  const probeSrv = http.createServer();
  const portalPort = await listenServer(probeSrv);
  probeSrv.close();

  const authFile = join(tmpRoot, 'auth.json');
  const devicesFile = join(tmpRoot, 'devices.json');
  const projectsFile = join(tmpRoot, 'projects.json');
  const ovisDevicesFile = join(tmpRoot, 'ovis-devices.json');
  const ovisEnvFile = join(tmpRoot, 'ovis-env');
  writeFileSync(ovisEnvFile, '');
  writeFileSync(ovisDevicesFile, JSON.stringify({ devices: [] }));
  writeFileSync(projectsFile, '[]');

  // Pre-seed a whitelisted device token for authenticated requests
  const { createHash } = await import('node:crypto');
  const testDeviceToken = 'test-stage020-drive-token-abcdef123456';
  const testWatchToken = 'test-stage020-watch-token-abcdef123456';
  writeFileSync(
    devicesFile,
    JSON.stringify({
      version: 1,
      devices: [
        {
          id: 'dev-drive-1',
          label: 'Test Drive',
          role: 'drive',
          source: 'codinghub',
          token_hash: createHash('sha256').update(testDeviceToken).digest('hex'),
          created_at: new Date().toISOString(),
        },
        {
          id: 'dev-watch-1',
          label: 'Test Watch',
          role: 'watch',
          source: 'codinghub',
          token_hash: createHash('sha256').update(testWatchToken).digest('hex'),
          created_at: new Date().toISOString(),
        },
      ],
      revoked: {},
    })
  );

  const serverProc = spawn(process.execPath, [join(HERE, 'src', 'server.mjs')], {
    env: {
      ...process.env,
      INITIALIZER_PORT: String(portalPort),
      OVIS_URL: `http://127.0.0.1:${upstreamPort}`,
      OVIS_ENV_FILE: ovisEnvFile,
      OVIS_DEVICES_FILE: ovisDevicesFile,
      CODINGHUB_AUTH_FILE: authFile,
      CODINGHUB_DEVICES_FILE: devicesFile,
      CODINGHUB_PROJECTS_FILE: projectsFile,
      CODINGHUB_BACKUP_DIR: join(tmpRoot, 'backups'),
      CODINGHUB_ROTATE_SETTINGS_FILE: join(tmpRoot, 'rotate-settings.json'),
      AGENT_PANEL_MANAGED: '0',
      AGENT_PANEL_UNIX_SOCKET: join(tmpRoot, 'agent-panel.sock'),
      CODINGHUB_PANEL_AUTOSTART: '0',
      HC_BIN: fakeHcBin,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let srvStderr = '';
  serverProc.stderr.on('data', (c) => { srvStderr += c.toString(); });

  try {
    await waitForHealth(portalPort);

    // T062-1: Normal browser GET / -> portal.html with Capacitor detector & steer button
    const rBrowser = await httpReq(portalPort, { path: '/' });
    assert.equal(rBrowser.status, 200);
    assert.ok(rBrowser.body.includes('CodingHub · 统一 AI 工作台'), 'normal browser gets portal.html');
    assert.ok(rBrowser.body.includes('ch_native_app=1'), 'portal.html contains iOS Capacitor cookie snippet');
    assert.ok(rBrowser.body.includes('⚡ 立即插话'), 'portal.html contains steer button');

    // T062-2: Android Ovis App -> direct top-level Ovis passthrough
    const rAndroid = await httpReq(portalPort, {
      path: '/',
      headers: { 'X-Requested-With': 'sh.ovis.app' },
    });
    assert.equal(rAndroid.status, 200);
    assert.equal(rAndroid.body, 'MOCK_OVIS:/', 'Android Ovis App must bypass portal.html');

    // T062-3: iOS Ovis App (cookie ch_native_app=1) -> direct top-level Ovis passthrough
    const rIos = await httpReq(portalPort, {
      path: '/',
      headers: { Cookie: 'ch_native_app=1' },
    });
    assert.equal(rIos.status, 200);
    assert.equal(rIos.body, 'MOCK_OVIS:/', 'iOS cookie ch_native_app=1 must bypass portal.html');

    // T062-4: /portal always serves portal.html even with app header
    const rForcePortal = await httpReq(portalPort, {
      path: '/portal',
      headers: { 'X-Requested-With': 'sh.ovis.app' },
    });
    assert.equal(rForcePortal.status, 200);
    assert.ok(rForcePortal.body.includes('CodingHub · 统一 AI 工作台'));

    // T063-1: Auth & CSRF & media type & role & allowlist negative cases
    const sameOriginHeaders = {
      Host: `127.0.0.1:${portalPort}`,
      Origin: `http://127.0.0.1:${portalPort}`,
      'Sec-Fetch-Site': 'same-origin',
      'Content-Type': 'application/json',
    };
    const rNoAuth = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: sameOriginHeaders,
      body: JSON.stringify({ pane_id: 't_agy', action: 'steer' }),
    });
    assert.equal(rNoAuth.status, 401, 'unauthenticated keys request must be 401');

    const rCrossOrigin = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: {
        ...sameOriginHeaders,
        'Sec-Fetch-Site': 'cross-site',
        Cookie: `ch_device=${testDeviceToken}`,
      },
      body: JSON.stringify({ pane_id: 't_agy', action: 'steer' }),
    });
    assert.equal(rCrossOrigin.status, 403, 'cross-site request must be 403');

    const rBadCt = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: {
        ...sameOriginHeaders,
        'Content-Type': 'text/plain',
        Cookie: `ch_device=${testDeviceToken}`,
      },
      body: '{}',
    });
    assert.equal(rBadCt.status, 415, 'non-JSON Content-Type must be 415');

    const rWatch = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: { ...sameOriginHeaders, Cookie: `ch_device=${testWatchToken}` },
      body: JSON.stringify({ pane_id: 't_agy', action: 'steer' }),
    });
    assert.equal(rWatch.status, 403, 'watch role must be forbidden from sending keys');

    const rBadPane = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: { ...sameOriginHeaders, Cookie: `ch_device=${testDeviceToken}` },
      body: JSON.stringify({ pane_id: '--flag-inject', action: 'key', key: 'esc' }),
    });
    assert.equal(rBadPane.status, 400, 'flag-like pane_id must be rejected');

    const rBadKey = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: { ...sameOriginHeaders, Cookie: `ch_device=${testDeviceToken}` },
      body: JSON.stringify({ pane_id: 't_agy', action: 'key', key: 'ctrl+d' }),
    });
    assert.equal(rBadKey.status, 400, 'non-allowlisted key must be rejected');

    // T063-2: Positive steer & explicit key cases
    const authHeaders = { ...sameOriginHeaders, Cookie: `ch_device=${testDeviceToken}` };
    const rAgy = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: authHeaders,
      body: JSON.stringify({ pane_id: 't_agy', action: 'steer' }),
    });
    assert.equal(rAgy.status, 200);
    assert.deepEqual(JSON.parse(rAgy.body), { ok: true, pane_id: 't_agy', engine: 'agy', key: 'alt+m' });

    const rCodex = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: authHeaders,
      body: JSON.stringify({ pane_id: 't_codex', action: 'steer' }),
    });
    assert.equal(rCodex.status, 200);
    assert.deepEqual(JSON.parse(rCodex.body), { ok: true, pane_id: 't_codex', engine: 'codex', key: 'esc' });

    const rClaude = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: authHeaders,
      body: JSON.stringify({ pane_id: 't_claude', action: 'steer' }),
    });
    assert.equal(rClaude.status, 200);
    assert.equal(JSON.parse(rClaude.body).skipped, true);

    const rBash = await httpReq(portalPort, {
      method: 'POST',
      path: '/_portal/api/pane/keys',
      headers: authHeaders,
      body: JSON.stringify({ pane_id: 't_bash', action: 'steer' }),
    });
    assert.equal(rBash.status, 400, 'unsupported engine steer must return 400');

    for (const k of ['alt+m', 'esc', 'ctrl+c', 'ctrl+o', 'shift+tab', 'ctrl+u']) {
      const rK = await httpReq(portalPort, {
        method: 'POST',
        path: '/_portal/api/pane/keys',
        headers: authHeaders,
        body: JSON.stringify({ pane_id: 't_agy', action: 'key', key: k }),
      });
      assert.equal(rK.status, 200, `allowlisted key ${k} must succeed`);
    }

    const hcLogLines = readFileSync(fakeHcLog, 'utf8').trim().split('\n');
    assert.equal(hcLogLines[0], 'keys t_agy alt+m');
    assert.equal(hcLogLines[1], 'keys t_codex esc');
    assert.equal(hcLogLines.length, 8, 'expected 2 steer + 6 explicit keys calls (claude skipped)');

    console.log('==> [5/5] 验证通过！');
  } finally {
    serverProc.kill('SIGTERM');
    mockOvisUpstream.close();
    if (srvStderr.trim()) {
      console.error('server stderr:', srvStderr.trim());
    }
  }

  console.log('==> [6/6] T116/I-042 agy 1.5.18 无 presence/*.lock 四级解析（argv/labels/粘性缓存/Fail-safe）...');
  resetAgyProxyCaches();

  // 零依赖宿主机状态：临时模拟 procRoot（mkdtempSync 下的 fake /proc）+ 自定义 runHc
  const s3Root = join(tmpRoot, 's3-proc');
  mkdirSync(s3Root, { recursive: true });
  const procRoot = join(s3Root, 'proc');
  const bootId = 'test-boot-id';
  mkdirSync(join(procRoot, 'sys', 'kernel', 'random'), { recursive: true });
  writeFileSync(join(procRoot, 'sys', 'kernel', 'random', 'boot_id'), `${bootId}\n`);

  // /proc/<pid>/stat 模拟：") " 之后 fields[19]（starttime）为 ticks
  const fakeStat = (ticks) => `1 (agy) S ${Array.from({ length: 18 }, () => '0').join(' ')} ${ticks}`;
  const writeProcPid = (pid, ticks, { environ = null, fdLinks = [] } = {}) => {
    const pidDir = join(procRoot, String(pid));
    mkdirSync(join(pidDir, 'fd'), { recursive: true });
    writeFileSync(join(pidDir, 'stat'), fakeStat(ticks));
    if (environ !== null) writeFileSync(join(pidDir, 'environ'), environ);
    for (const [name, target] of fdLinks) symlinkSync(target, join(pidDir, 'fd', name));
    return `${bootId}:${ticks}`;
  };
  const fakeRunHc = (paneJson) => async (args) => {
    if (Array.isArray(args) && args[0] === 'get' && typeof args[1] === 'string') {
      return { error: null, out: JSON.stringify(paneJson) };
    }
    return { error: 'unexpected hc args in S3 mock', out: '' };
  };
  const writeTranscript = (root, session) => {
    const dir = join(root, 'brain', session, '.system_generated', 'logs');
    mkdirSync(dir, { recursive: true });
    const file = join(dir, 'transcript_full.jsonl');
    writeFileSync(file, stepLine({ step_index: 0, type: 'USER_INPUT', status: 'DONE', content: 'S3' }));
    return file;
  };

  // 6a. 无 lock：--conversation <uuid> + fd log/cli-*.log 成功解析（含 --conversation=<uuid> 形态）
  {
    const root = join(s3Root, 'home1', '.gemini', 'antigravity-cli');
    const uuid = '9f1a2b3c-4d5e-4f60-8a71-9b8c7d6e5f40';
    const transcript = writeTranscript(root, uuid);
    mkdirSync(join(root, 'log'), { recursive: true });
    writeFileSync(join(root, 'log', 'cli-chat.log'), '');
    const pid = 41001;
    const started = writeProcPid(pid, 1001, { fdLinks: [['0', join(root, 'log', 'cli-chat.log')]] });
    const store = await resolveAgyStoreForPane('pane-s3-argv', {
      runHc: fakeRunHc({ state: 'live', foreground: { pid, name: 'agy', argv: ['agy', '--conversation', uuid] } }),
      procRoot,
      useCache: false,
    });
    assert.ok(store, '6a: --conversation + fd log/cli-*.log must resolve without presence lock');
    assert.equal(store.session, uuid);
    assert.equal(store.root, root);
    assert.equal(store.path, transcript);
    assert.equal(store.pid, pid);
    assert.equal(store.started, started);
    const storeEq = await resolveAgyStoreForPane('pane-s3-argv-eq', {
      runHc: fakeRunHc({ state: 'live', foreground: { pid, name: 'agy', argv: ['agy', `--conversation=${uuid}`] } }),
      procRoot,
      useCache: false,
    });
    assert.ok(storeEq, '6a: --conversation=<uuid> form must resolve too');
    assert.equal(storeEq.session, uuid);
  }

  // 6b. 无 lock 且无 --conversation：labels['agent_panel.session_id'] + environ HOME 成功解析
  {
    const home = join(s3Root, 'home2');
    const root = join(home, '.gemini', 'antigravity-cli');
    const uuid = 'a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d';
    writeTranscript(root, uuid);
    const pid = 41002;
    writeProcPid(pid, 1002, {
      environ: `HOME=${home}\0LANG=C.UTF-8\0`,
      fdLinks: [['1', join(s3Root, 'plain-output.txt')]], // 非 log/cli-*.log，须走 environ 兜底
    });
    const paneJson = {
      state: 'live',
      foreground: { pid, name: 'agy', argv: ['agy'] },
      labels: { 'agent_panel.session_id': uuid },
    };
    const store = await resolveAgyStoreForPane('pane-s3-labels', {
      runHc: fakeRunHc(paneJson),
      procRoot,
      useCache: false,
    });
    assert.ok(store, '6b: labels session_id + environ HOME must resolve without lock/argv');
    assert.equal(store.session, uuid);
    assert.equal(store.root, join(home, '.gemini', 'antigravity-cli'));
    const storeUpper = await resolveAgyStoreForPane('pane-s3-labels-upper', {
      runHc: fakeRunHc({
        ...paneJson,
        labels: { 'agent_panel.session_id': 'A1B2C3D4-E5F6-4A7B-8C9D-0E1F2A3B4C5D' },
      }),
      procRoot,
      useCache: false,
    });
    assert.ok(storeUpper, '6b: uppercase label UUID must still strictly match UUID_RE');
    assert.equal(storeUpper.session, uuid, 'uppercase label UUID must normalize to lowercase session');
  }

  // 6c. 粘性缓存：A.lock 命中后移除，同一 (pid, started) 仍解析到 A；随后出现 B.lock 立即切换为 B
  {
    const agyHome = join(s3Root, 'agyhome3');
    const presence = join(agyHome, 'presence');
    mkdirSync(presence, { recursive: true });
    const uuidA = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
    const uuidB = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
    writeTranscript(agyHome, uuidA);
    writeTranscript(agyHome, uuidB);
    const lockA = join(presence, `${uuidA}.lock`);
    const lockB = join(presence, `${uuidB}.lock`);
    writeFileSync(lockA, '');
    const pid = 41003;
    const fdLink = join(procRoot, String(pid), 'fd', '0');
    writeProcPid(pid, 1003, { fdLinks: [['0', lockA]] });
    const opts = { runHc: fakeRunHc({ state: 'live', foreground: { pid, name: 'agy', argv: [] } }), procRoot };

    const first = await resolveAgyStoreForPane('pane-s3-sticky', opts);
    assert.ok(first, '6c: live lock A must resolve');
    assert.equal(first.session, uuidA);

    rmSync(lockA);
    await sleep(1250); // 越过 PANE_STORE_TTL_MS=1200，强制重解析走粘性 pidStoreCache
    const sticky = await resolveAgyStoreForPane('pane-s3-sticky', opts);
    assert.ok(sticky, '6c: same (pid, started) must resolve via sticky cache after lock removal');
    assert.equal(sticky.session, uuidA, 'sticky cache must still bind to A');

    writeFileSync(lockB, '');
    rmSync(fdLink);
    symlinkSync(lockB, fdLink); // agy 关旧 fd 开新 fd：锁切到 B
    await sleep(1250);
    const switched = await resolveAgyStoreForPane('pane-s3-sticky', opts);
    assert.ok(switched, '6c: live lock B must resolve');
    assert.equal(switched.session, uuidB, 'new live lock B must win over sticky A immediately');
  }

  // 6d. Fail-safe：非法 UUID / PID starttime 变更 / transcript 缺失或为空 → 一律 null（绝不抛异常）
  {
    // 非法 UUID（argv 与 labels 均非法，含路径穿越形态）
    const root4 = join(s3Root, 'home4', '.gemini', 'antigravity-cli');
    mkdirSync(join(root4, 'log'), { recursive: true });
    writeFileSync(join(root4, 'log', 'cli-chat.log'), '');
    writeProcPid(41004, 1004, { fdLinks: [['0', join(root4, 'log', 'cli-chat.log')]] });
    const bad = await resolveAgyStoreForPane('pane-s3-baduuid', {
      runHc: fakeRunHc({
        state: 'live',
        foreground: { pid: 41004, name: 'agy', argv: ['agy', '--conversation=not-a-uuid'] },
        labels: { 'agent_panel.session_id': '../../evil' },
      }),
      procRoot,
      useCache: false,
    });
    assert.equal(bad, null, '6d: invalid UUID in argv/labels must return null (traversal blocked)');

    // PID starttime 变更：先经 A.lock 建立缓存，再改 stat starttime + 撤锁 → null
    const agyHome5 = join(s3Root, 'agyhome5');
    const presence5 = join(agyHome5, 'presence');
    mkdirSync(presence5, { recursive: true });
    const uuid5 = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc';
    writeTranscript(agyHome5, uuid5);
    const lock5 = join(presence5, `${uuid5}.lock`);
    writeFileSync(lock5, '');
    writeProcPid(41005, 1005, { fdLinks: [['0', lock5]] });
    const runHc5 = fakeRunHc({ state: 'live', foreground: { pid: 41005, name: 'agy', argv: [] } });
    const established = await resolveAgyStoreForPane('pane-s5-reuse', { runHc: runHc5, procRoot });
    assert.equal(established?.session, uuid5, '6d: lock must establish before starttime change');
    rmSync(lock5);
    writeFileSync(join(procRoot, '41005', 'stat'), fakeStat(1006)); // PID 复用：starttime 变更
    const reused = await resolveAgyStoreForPane('pane-s5-reuse', { runHc: runHc5, procRoot });
    assert.equal(reused, null, '6d: PID starttime change must invalidate caches and return null');

    // transcript_full.jsonl 缺失
    const root6 = join(s3Root, 'home6', '.gemini', 'antigravity-cli');
    mkdirSync(join(root6, 'log'), { recursive: true });
    writeFileSync(join(root6, 'log', 'cli-chat.log'), '');
    writeProcPid(41006, 1007, { fdLinks: [['0', join(root6, 'log', 'cli-chat.log')]] });
    const missing = await resolveAgyStoreForPane('pane-s3-missing', {
      runHc: fakeRunHc({
        state: 'live',
        foreground: { pid: 41006, name: 'agy', argv: ['agy', '--conversation', 'dddddddd-dddd-4ddd-8ddd-dddddddddddd'] },
      }),
      procRoot,
      useCache: false,
    });
    assert.equal(missing, null, '6d: missing transcript_full.jsonl must return null');

    // transcript_full.jsonl 为空（size == 0）
    const uuid7 = 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee';
    const root7 = join(s3Root, 'home7', '.gemini', 'antigravity-cli');
    const logDir7 = join(root7, 'brain', uuid7, '.system_generated', 'logs');
    mkdirSync(logDir7, { recursive: true });
    writeFileSync(join(logDir7, 'transcript_full.jsonl'), '');
    mkdirSync(join(root7, 'log'), { recursive: true });
    writeFileSync(join(root7, 'log', 'cli-chat.log'), '');
    writeProcPid(41007, 1008, { fdLinks: [['0', join(root7, 'log', 'cli-chat.log')]] });
    const empty = await resolveAgyStoreForPane('pane-s3-empty', {
      runHc: fakeRunHc({
        state: 'live',
        foreground: { pid: 41007, name: 'agy', argv: ['agy', '--conversation', uuid7] },
      }),
      procRoot,
      useCache: false,
    });
    assert.equal(empty, null, '6d: empty (size 0) transcript_full.jsonl must return null');
  }

  console.log('==> [7/7] T129/I-046 agy 进程独占 log/cli-*.log 尾扫零盲区（五级优先级 ② / Fail-safe）...');
  resetAgyProxyCaches();

  // 零依赖宿主机状态：独立临时目录放 agy 家目录与日志；/proc 伪树复用第 6 节同款 fake procRoot（writeProcPid 已绑定该根，pid 区间不重叠）
  const s4Root = join(tmpRoot, 's4-proc');
  mkdirSync(s4Root, { recursive: true });
  const s4PaneJson = (pid, argv = ['agy'], labels = undefined) => ({
    state: 'live',
    ...(labels ? { labels } : {}),
    foreground: { pid, name: 'agy', argv },
  });
  const s4Resolve = (paneId, paneJson) => resolveAgyStoreForPane(paneId, {
    runHc: fakeRunHc(paneJson),
    procRoot,
    useCache: false,
  });

  // 7a. 纯新建会话：无 presence lock、无 --conversation、无 labels —— 仅靠进程持有的 cli 日志尾扫命中；
  //     ListConversations 批量汇总行位于最新真身行之下（用户开过 /resume 选择器）也必须被排除
  {
    const root = join(s4Root, 'home-a', '.gemini', 'antigravity-cli');
    const uuidNew = 'a7a7a7a7-b7b7-4c7c-8d8d-e7e7e7e7e7e7';
    const uuidBatch = '99999999-8888-7777-6666-555555555555';
    const transcript = writeTranscript(root, uuidNew);
    const logPath = join(root, 'log', 'cli-chat.log');
    mkdirSync(join(root, 'log'), { recursive: true });
    writeFileSync(
      logPath,
      [
        '[2026-01-01T00:00:00.000Z info] Opening database for conversation dddddddd-dddd-4ddd-8ddd-dddddddddddd',
        '[2026-01-01T00:01:00.000Z debug] cascade_id:cccccccc-cccc-4ccc-8ccc-cccccccccccc',
        `[2026-01-01T00:02:00.000Z info] Starting conversation update stream for ${uuidNew}`,
        `[2026-01-01T00:03:00.000Z info] ListConversations rpc done: conversation ${uuidBatch} (2 items)`,
        '',
      ].join('\n')
    );
    assert.equal(
      extractLatestConversationUuidFromLogFile(logPath),
      uuidNew,
      '7a: tail scan must return newest real conversation and skip the ListConversations batch line below it'
    );
    const pid = 41011;
    const started = writeProcPid(pid, 2001, { fdLinks: [['0', logPath]] });
    const store = await s4Resolve('pane-s4-fresh', s4PaneJson(pid));
    assert.ok(store, '7a: fresh conversation with no lock/argv/labels must resolve via held log tail scan');
    assert.equal(store.session, uuidNew);
    assert.equal(store.root, root);
    assert.equal(store.path, transcript);
    assert.equal(store.pid, pid);
    assert.equal(store.started, started);
    assert.equal(agyStoreFromHeldLogFd([logPath])?.session, uuidNew, '7a: agyStoreFromHeldLogFd must hit directly');
    assert.equal(agyStoreFromHeldLogFd([join(root, 'other.txt'), '/dev/null']), null, '7a: no held cli log fd -> null');
  }

  // 7b. /resume 切换：cli 日志尾扫新 UUID（优先级②）必须覆盖 argv 中残留的旧 --conversation UUID（优先级④）
  {
    const root = join(s4Root, 'home-b', '.gemini', 'antigravity-cli');
    const uuidOld = 'b0b0b0b0-1111-4222-8333-b0b0b0b0b0b0';
    const uuidResumed = 'c0c0c0c0-1111-4222-8333-c0c0c0c0c0c0';
    writeTranscript(root, uuidOld);
    const transcriptNew = writeTranscript(root, uuidResumed);
    const logPath = join(root, 'log', 'cli-chat.log');
    mkdirSync(join(root, 'log'), { recursive: true });
    // 阶段 1：进程以 --conversation <uuidOld> 启动，日志尾 = uuidOld
    writeFileSync(logPath, `[2026-01-01T00:00:00.000Z info] Starting conversation update stream for ${uuidOld}\n`);
    const pid = 41012;
    const started = writeProcPid(pid, 2002, { fdLinks: [['0', logPath]] });
    const paneJsonB = s4PaneJson(pid, ['agy', '--conversation', uuidOld]);
    const before = await s4Resolve('pane-s4-resume', paneJsonB);
    assert.equal(before?.session, uuidOld, '7b: pre-switch resolves to uuidOld (tail == argv, same answer)');

    // 阶段 2：TUI 内 /resume 切到新会话（无 presence lock，argv 仍是旧 uuid），cli 日志尾部追加新对话行
    appendFileSync(
      logPath,
      '[2026-01-01T00:05:00.000Z info] ListConversations picker opened\n' +
        `[2026-01-01T00:06:00.000Z info] Starting conversation update stream for ${uuidResumed}\n`
    );
    const after = await s4Resolve('pane-s4-resume', paneJsonB);
    assert.ok(after, '7b: post-switch must still resolve');
    assert.equal(after.session, uuidResumed, '7b: tail scan (priority 2) must override stale argv --conversation (priority 4)');
    assert.equal(after.path, transcriptNew);
    assert.equal(after.pid, pid);
    assert.equal(after.started, started);
  }

  // 7c. 空日志 / 无匹配行 Fail-safe 安全回落 null；「仅读尾部 ≤ maxTailBytes」边界证明
  {
    const root = join(s4Root, 'home-c', '.gemini', 'antigravity-cli');
    const logPath = join(root, 'log', 'cli-chat.log');
    mkdirSync(join(root, 'log'), { recursive: true });
    writeFileSync(logPath, '');
    const pid = 41013;
    writeProcPid(pid, 2003, { fdLinks: [['0', logPath]] });
    assert.equal(extractLatestConversationUuidFromLogFile(logPath), null, '7c: empty log must scan to null');
    assert.equal(await s4Resolve('pane-s4-empty', s4PaneJson(pid)), null, '7c: empty held log + no other candidates -> null');

    writeFileSync(
      logPath,
      '[2026-01-01T00:00:00.000Z info] ListConversations returned 5: conversation dddddddd-dddd-4ddd-8ddd-dddddddddddd\n[info] heartbeat ok\n'
    );
    assert.equal(extractLatestConversationUuidFromLogFile(logPath), null, '7c: batch-summary-only log must scan to null');
    assert.equal(await s4Resolve('pane-s4-nomatch', s4PaneJson(pid)), null, '7c: no-match held log + no other candidates -> null');

    assert.equal(
      extractLatestConversationUuidFromLogFile(join(s4Root, 'absent-cli.log')),
      null,
      '7c: missing log file must fail safe to null'
    );

    // 仅读尾部证明：>256 KiB 大日志唯一 uuid 行在头部（默认 256 KiB 窗外）→ null；
    // 显式放大 maxTailBytes 覆盖头部 → 命中（证明 maxTailBytes 参数真实生效、默认绝不整文件读入）
    const bigPath = join(s4Root, 'big-cli.log');
    const uuidHead = 'e0e0e0e0-1111-4222-8333-e0e0e0e0e0e0';
    writeFileSync(bigPath, `[info] Starting conversation update stream for ${uuidHead}\n${'y'.repeat(300 * 1024)}\n`);
    assert.equal(
      extractLatestConversationUuidFromLogFile(bigPath),
      null,
      '7c: head uuid beyond default 256 KiB tail window must not be seen (tail-only read)'
    );
    assert.equal(
      extractLatestConversationUuidFromLogFile(bigPath, 400 * 1024),
      uuidHead,
      '7c: explicit larger maxTailBytes must cover the head uuid'
    );
  }

  resetAgyProxyCaches();
}

run()
  .then(() => {
    rmSync(tmpRoot, { recursive: true, force: true });
    console.log('✓ STAGE_020_TESTS_ALL_GREEN');
  })
  .catch((err) => {
    rmSync(tmpRoot, { recursive: true, force: true });
    console.error('✗ STAGE_020_TESTS_FAILED:', err);
    process.exit(1);
  });
