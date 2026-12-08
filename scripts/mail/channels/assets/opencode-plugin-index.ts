// @ts-nocheck — `@opencode/plugin` 由 opencode 服务端运行时提供（CodingHub 不随包分发包），
// 本文件以 opencode 2.4.x 的 v2 插件写法编写：import { Plugin } from "@opencode/plugin" +
// `export default Plugin.define({ id, async setup(ctx) { ... } })`。
//
// CodingHub 邮局 opencode 项目插件（opencode-plugin 通道资产）：
//   - 加载时写 plugin.state.json（{ pid, loadedAt, version, directory }），probe 以 pid 存活判「已加载」；
//   - 轮询 spool.jsonl，每条 `{ id, sessionId, text, model? }` 按行内 sessionId（或环境变量显式指定）
//     定向调用 `ctx.session.prompt({ sessionID, text, model? })`；行内可选 model
//     （`{ providerID, modelID }` 对象或 `"provider/model"` 字符串）合法才随行透传；
//   - 行内与环境变量都没有 sessionId 时只记 error，绝不用会话列表首元素兜底串话；
//   - 每次投递把 `{ t, ev: 'prompted', id, sessionId, admitted, err }` 追加到 ack.jsonl。
//
// 入队判据（ADMIT_RACE_MS = 80）：`ctx.session.prompt` 的 Promise 要等整轮回复结束才 resolve，
// 故只等有界竞态窗口——窗口内 reject 判 admitted:false；窗口内 resolve 或窗口后仍 pending
// （已受理回合）立即写 admitted:true，并给后台 Promise 挂 catch 记 prompt-late-error。
//
// 环境变量：
//   CODINGHUB_OPENCODE_PLUGIN_DIR       席位信筒目录（0700；缺省 <tmp>/codinghub-mail-plugin/pid-<pid>）
//   CODINGHUB_OPENCODE_SESSION_ID       本会话显式目标（可选；行内 sessionId 优先）
//   CODINGHUB_OPENCODE_PLUGIN_POLL_MS   轮询间隔（默认 300，最小 20）
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { Plugin } from "@opencode/plugin";

function ensurePrivateDir(dir) {
  let existed = true;
  try {
    statSync(dir);
  } catch {
    existed = false;
  }
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (!existed) {
    try {
      chmodSync(dir, 0o700);
    } catch {
      /* 非 POSIX 环境忽略 */
    }
  }
}

function writePrivateAtomic(file, content) {
  const tmp = `${file}.tmp-${process.pid}-${Math.random().toString(16).slice(2)}`;
  writeFileSync(tmp, content, { mode: 0o600 });
  try {
    chmodSync(tmp, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
  try {
    renameSync(tmp, file);
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* 忽略 */
    }
    throw err;
  }
}

function appendPrivate(file, line) {
  appendFileSync(file, line, { mode: 0o600 });
  try {
    chmodSync(file, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
}

function trimEnv(value) {
  return String(value ?? "").trim();
}

/** 入队判据竞态窗口（ms）：窗口内 resolve/reject 判真，窗口后仍 pending 视为引擎已受理。 */
const ADMIT_RACE_MS = 80;

/**
 * 归一化行内可选 model：只接受 `{ providerID, modelID }` 对象或 `"provider/model"` 字符串。
 * 未传 / 形态非法返回 null（prompt 参数不带 model，回落到会话默认模型）。
 */
function resolveModel(value) {
  if (value === null || value === undefined) return null;
  if (typeof value === "string") {
    const text = value.trim();
    const slash = text.indexOf("/");
    if (slash <= 0 || slash >= text.length - 1) return null;
    const providerID = text.slice(0, slash).trim();
    const modelID = text.slice(slash + 1).trim();
    return providerID.length > 0 && modelID.length > 0 ? { providerID, modelID } : null;
  }
  if (typeof value === "object" && !Array.isArray(value)) {
    const providerID = trimEnv(value.providerID);
    const modelID = trimEnv(value.modelID);
    return providerID.length > 0 && modelID.length > 0 ? { providerID, modelID } : null;
  }
  return null;
}

/** 解析本次插件实例的目录与参数（每次加载都从 env 读，便于测试隔离）。 */
export function resolveSettings(env = process.env) {
  const explicit = trimEnv(env.CODINGHUB_OPENCODE_PLUGIN_DIR);
  const dir = explicit.length > 0 ? explicit : join(tmpdir(), "codinghub-mail-plugin", `pid-${process.pid}`);
  const sessionID = trimEnv(env.CODINGHUB_OPENCODE_SESSION_ID);
  const pollRaw = Number.parseInt(trimEnv(env.CODINGHUB_OPENCODE_PLUGIN_POLL_MS), 10);
  const pollMs = Number.isFinite(pollRaw) && pollRaw >= 20 ? pollRaw : 300;
  return { dir, sessionID, pollMs };
}

/** 信筒固定文件名。 */
export function pluginPaths(dir) {
  return {
    dir,
    statePath: join(dir, "plugin.state.json"),
    spoolPath: join(dir, "spool.jsonl"),
    ackPath: join(dir, "ack.jsonl"),
  };
}

export default Plugin.define({
  id: "codinghub-mail",
  async setup(ctx) {
    const settings = resolveSettings(process.env);
    const paths = pluginPaths(settings.dir);
    ensurePrivateDir(paths.dir);

    const loadedAt = new Date().toISOString();
    let polling = false;
    let disposed = false;

    const recordAck = (record) => {
      try {
        appendPrivate(paths.ackPath, `${JSON.stringify({ t: new Date().toISOString(), pid: process.pid, ...record })}\n`);
      } catch {
        /* 回执失败不影响后续投递 */
      }
    };

    /**
     * 有界入队判据（详见文件头）。返回 { admitted: true } 或 { admitted: false, err }。
     * 窗口过后仍 pending 的 Promise 挂 catch 记 prompt-late-error，绝不留未捕获拒绝。
     */
    const admitWithinRace = (value, id, sessionID) => {
      const promise = Promise.resolve(value);
      return new Promise((resolve) => {
        let settled = false;
        let timer = null;
        const settle = (result) => {
          if (settled) return;
          settled = true;
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          resolve(result);
        };
        timer = setTimeout(() => {
          timer = null;
          settle({ admitted: true });
          promise.catch((e) => {
            recordAck({
              ev: "prompt-late-error",
              id,
              sessionId: sessionID,
              admitted: false,
              err: String(e?.message ?? e).slice(0, 200),
            });
          });
        }, ADMIT_RACE_MS);
        if (typeof timer?.unref === "function") timer.unref();
        promise.then(
          () => settle({ admitted: true }),
          (e) => settle({ admitted: false, err: String(e?.message ?? e).slice(0, 200) || "prompt_failed" }),
        );
      });
    };

    const writeState = () => {
      try {
        writePrivateAtomic(
          paths.statePath,
          JSON.stringify({
            pid: process.pid,
            loadedAt,
            version: ctx?.app?.version ?? null,
            directory: ctx?.location?.directory ?? null,
          }),
        );
      } catch {
        /* 状态写失败不阻断投递 */
      }
    };
    writeState();

    /** 原子取走 spool（rename 后再读，期间新写入落到新文件，不丢信）。 */
    const takeSpool = () => {
      if (!existsSync(paths.spoolPath)) return [];
      const frozen = `${paths.spoolPath}.take-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
      try {
        renameSync(paths.spoolPath, frozen);
      } catch {
        return [];
      }
      let text = "";
      try {
        text = readFileSync(frozen, "utf8");
      } catch {
        text = "";
      } finally {
        try {
          unlinkSync(frozen);
        } catch {
          /* 忽略 */
        }
      }
      return text.split("\n").filter((line) => line.trim().length > 0);
    };

    const processEntry = async (line) => {
      let entry = null;
      try {
        entry = JSON.parse(line);
      } catch {
        recordAck({ ev: "prompted", id: null, sessionId: null, admitted: false, err: "bad_entry_json" });
        return;
      }
      if (entry === null || typeof entry !== "object" || Array.isArray(entry) || typeof entry.text !== "string") {
        recordAck({ ev: "prompted", id: null, sessionId: null, admitted: false, err: "bad_entry_shape" });
        return;
      }
      const id = entry.id !== null && entry.id !== undefined ? String(entry.id) : null;
      const lineSession = trimEnv(entry.sessionId);
      const sessionID = lineSession.length > 0 ? lineSession : settings.sessionID;
      if (sessionID.length === 0) {
        // 绝不取会话列表首元素兜底：没有显式目标就只记 error，不乱投。
        recordAck({ ev: "prompted", id, sessionId: null, admitted: false, err: "missing_session_id" });
        return;
      }
      let err = null;
      try {
        if (!ctx?.session || typeof ctx.session.prompt !== "function") {
          throw new Error("session_prompt_unavailable");
        }
        const model = resolveModel(entry.model);
        const result = ctx.session.prompt({ sessionID, text: entry.text, ...(model ? { model } : {}) });
        if (result && typeof result.then === "function") {
          const admission = await admitWithinRace(result, id, sessionID);
          if (!admission.admitted) err = admission.err;
        }
      } catch (e) {
        err = String(e?.message ?? e).slice(0, 200) || "prompt_failed";
      }
      recordAck({ ev: "prompted", id, sessionId: sessionID, admitted: err === null, err });
    };

    const timer = setInterval(() => {
      if (disposed || polling) return;
      polling = true;
      (async () => {
        try {
          const lines = takeSpool();
          for (const line of lines) await processEntry(line);
        } catch (e) {
          recordAck({ ev: "prompted", id: null, sessionId: null, admitted: false, err: String(e?.message ?? e) });
        } finally {
          polling = false;
        }
      })();
    }, settings.pollMs);

    return function dispose() {
      if (disposed) return;
      disposed = true;
      clearInterval(timer);
      try {
        unlinkSync(paths.statePath);
      } catch {
        /* 已不存在 */
      }
    };
  },
});
