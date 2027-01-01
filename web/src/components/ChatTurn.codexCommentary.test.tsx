import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import type { ConversationPart, ConversationTurn } from "../../shared/protocol.ts";
import { ChatRowMemoryContext, type ChatRowMemory } from "../lib/chatRowState.tsx";
import { openPage, type Page } from "../lib/page.fixture.ts";
import { SettingsProvider } from "../lib/settings.ts";
import { endedOnAnswer, isLiveWorkTurn, splitTurn, turnSegments, visibleWorkParts } from "../lib/workBlocks.ts";
import { Turn } from "./ChatTurn.tsx";

const execTool = (cmd: string): ConversationPart => ({
  kind: "tool",
  name: "exec_command",
  summary: cmd,
  input: JSON.stringify({ cmd }),
  output: "ok",
});
const commentary = (text: string): ConversationPart => ({ kind: "text", text, phase: "commentary" });
const finalAnswer = (text: string): ConversationPart => ({ kind: "text", text, phase: "final_answer" });

const CODEX_PROGRESS_PARTS: ConversationPart[] = [
  execTool("ls -la"), execTool("git status"), execTool("rg phase"), execTool("wc -l workBlocks.ts"),
  commentary("进度回复 1：已完成源码定界。"),
  execTool("bun test workBlocks"), execTool("git diff --stat"), execTool("rg commentary"), execTool("cat package.json"),
  commentary("进度回复 2：已修正分段逻辑并验证单测。"),
  execTool("bun test ChatTurn"), execTool("python3 ratchet"), execTool("git status -s"), execTool("echo done"),
  commentary("进度回复 3：即将收尾汇总结果。"),
  finalAnswer("最终答复：三段进度文字均已按原序常显。"),
];

const EXPECTED_TEXTS = [
  "进度回复 1：已完成源码定界。",
  "进度回复 2：已修正分段逻辑并验证单测。",
  "进度回复 3：即将收尾汇总结果。",
  "最终答复：三段进度文字均已按原序常显。",
];

function renderStatic(parts: ConversationPart[], live: boolean, foldWork: boolean): string {
  const turn: ConversationTurn = { role: "assistant", ts: "2026-12-27T08:00:00Z", end_ts: "2026-12-27T08:01:00Z", parts };
  const languages = Object.getOwnPropertyDescriptor(navigator, "languages");
  Object.defineProperty(navigator, "languages", { configurable: true, value: ["en"] });
  try {
    return renderToStaticMarkup(createElement(SettingsProvider, {
      children: createElement(Turn, { paneId: "w1:p1", turn, rowKey: "codex:1", live, waiting: false, showThinking: false, foldWork }),
    }));
  } finally {
    if (languages) Object.defineProperty(navigator, "languages", languages);
    else Reflect.deleteProperty(navigator, "languages");
  }
}

function assertOrderOnce(text: string, needles: readonly string[]) {
  let prev = -1;
  for (const needle of needles) {
    const first = text.indexOf(needle);
    expect(first).toBeGreaterThan(prev);
    expect(text.indexOf(needle, first + needle.length)).toBe(-1);
    prev = first;
  }
}

describe("I-613 Codex commentary prose visibility and work folding", () => {
  it("keeps 3 commentary replies and final answer visible in order with all 3 exec groups folded", () => {
    const segments = turnSegments(CODEX_PROGRESS_PARTS);
    expect(segments.map((s) => `${s.kind}:${s.parts.length}`)).toEqual([
      "work:4", "answer:1", "work:4", "answer:1", "work:4", "answer:2",
    ]);
    for (const foldWork of [true, false]) {
      const html = renderStatic(CODEX_PROGRESS_PARTS, false, foldWork);
      assertOrderOnce(html, EXPECTED_TEXTS);
      const states = [...html.matchAll(/class="work-block-head" aria-expanded="(true|false)"/g)].map((m) => m[1]);
      expect(states).toEqual(["false", "false", "false"]);
    }
    // Copy button answerText (ChatTurn.tsx:691) includes all commentary + final_answer prose in order
    expect(splitTurn(CODEX_PROGRESS_PARTS).answer.map((p) => p.text)).toEqual(EXPECTED_TEXTS);
  });

  it("keeps isLiveWorkTurn and ChatView workBlockLive active on intermediate commentary and settles on final_answer", () => {
    const midTurn: ConversationTurn = { role: "assistant", ts: "2026-12-27T08:00:00Z", parts: CODEX_PROGRESS_PARTS.slice(0, 10) };
    const endTurn: ConversationTurn = { role: "assistant", ts: "2026-12-27T08:00:00Z", parts: CODEX_PROGRESS_PARTS };
    expect(endedOnAnswer(midTurn)).toBe(false);
    expect(isLiveWorkTurn(midTurn, true, "working")).toBe(true);
    const midSplit = splitTurn(midTurn.parts);
    expect(visibleWorkParts(midSplit.work, false).length > 0 || midSplit.answer.length === 0).toBe(true);
    expect(endedOnAnswer(endTurn)).toBe(true);
    expect(isLiveWorkTurn(endTurn, true, "working")).toBe(false);
  });

  describe("streaming, next turn append, and remount reload", () => {
    let page: Page;
    let resizeObserver: PropertyDescriptor | undefined;
    let memory: ChatRowMemory;

    beforeEach(() => {
      page = openPage();
      resizeObserver = Object.getOwnPropertyDescriptor(globalThis, "ResizeObserver");
      Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: page.window.ResizeObserver });
      memory = { toggles: new Map(), outputs: new Map(), runs: new Map(), dormant: new Map() };
    });

    afterEach(async () => {
      await page.close();
      if (resizeObserver) Object.defineProperty(globalThis, "ResizeObserver", resizeObserver);
      else Reflect.deleteProperty(globalThis, "ResizeObserver");
    });

    it("preserves all commentary replies across live streaming, turn append, and remount reload", async () => {
      const drawTurns = async (turns: { key: string; turn: ConversationTurn; live: boolean }[]) => {
        await page.render(createElement(ChatRowMemoryContext.Provider, {
          value: memory,
          children: createElement(SettingsProvider, {
            children: createElement("div", null, ...turns.map((t) =>
              createElement(Turn, { key: t.key, paneId: "w1:p1", turn: t.turn, rowKey: t.key, live: t.live, waiting: false, showThinking: false, foldWork: true }))),
          }),
        }));
      };
      const firstTurn = (parts: ConversationPart[]): ConversationTurn => ({ role: "assistant", ts: "2026-12-27T08:00:00Z", parts });
      await drawTurns([{ key: "t1", turn: firstTurn(CODEX_PROGRESS_PARTS.slice(0, 5)), live: true }]);
      assertOrderOnce(page.container.textContent || "", EXPECTED_TEXTS.slice(0, 1));
      await drawTurns([{ key: "t1", turn: firstTurn(CODEX_PROGRESS_PARTS), live: false }]);
      assertOrderOnce(page.container.textContent || "", EXPECTED_TEXTS);
      const nextTurn: ConversationTurn = { role: "assistant", ts: "2026-12-27T08:02:00Z", parts: [execTool("ls"), commentary("第二回合进度"), finalAnswer("第二回合完成")] };
      const twoTurns = [{ key: "t1", turn: firstTurn(CODEX_PROGRESS_PARTS), live: false }, { key: "t2", turn: nextTurn, live: false }];
      await drawTurns(twoTurns);
      assertOrderOnce(page.container.textContent || "", [...EXPECTED_TEXTS, "第二回合进度", "第二回合完成"]);
      await page.render(null);
      await drawTurns(twoTurns);
      assertOrderOnce(page.container.textContent || "", [...EXPECTED_TEXTS, "第二回合进度", "第二回合完成"]);
    });
  });
});
