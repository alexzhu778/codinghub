import { expect, it } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import * as compose from "./compose.ts";
import { activeTrigger } from "./mentions.ts";
import { useComposerSends, type ComposerSendsDeps } from "./useComposerSends.ts";
import { paneStorageId } from "../../shared/machines.ts";
import { composerDraftKey, composerDrafts } from "./composerDraft.ts";
import { currentWaitingSends, forgetWaitingSends, settleWaitingSends, waitingKey } from "./sentWaiting.ts";
import type { HerdrSocket, SubmitResult } from "./ws.ts";
import type { ConversationTurn, InteractivePrompt } from "../../shared/protocol.ts";

function makeSends(pane: string, answer: SubmitResult, extra: Partial<ComposerSendsDeps> = {}) {
  const sent: Array<{ text: string; delivery: string }> = [];
  const shown: string[] = [];
  let actions!: ReturnType<typeof useComposerSends>;
  function Composer() {
    const deps: Partial<ComposerSendsDeps> = {
      agent: "claude", paneId: pane, paneRef: { current: pane }, machineId: "local", queueOwner: paneStorageId("local", pane),
      socketRef: { current: { connected: true, featuresListed: () => true, typesArrows: () => false } as unknown as HerdrSocket },
      sessionRef: { current: null }, pendingScopeRef: { current: "scope" },
      heldRef: { current: false }, secretRef: { current: null }, observeRef: { current: false }, draftHeldForRef: { current: null },
      stillOpenRef: { current: null }, stillOpenNotedRef: { current: false }, chatNavigation: { current: 0 }, setChatLocalSend: () => {},
      ended: false, heldByOpenQueue: false, answering: null, answerPending: false, pendingAnswer: null, settings: { autoSendQueued: false },
      knownOutcomes: () => [], inputRowNow: () => "ready", showSentCommand: (_p, text) => { shown.push(text); },
      stillOpenNote: (open) => `still open: ${open.command}`,
      t: (text) => text,
      submitComposerMessage: (text, delivery) => { sent.push({ text, delivery }); return Promise.resolve(answer); },
      ...extra,
    };
    actions = useComposerSends(deps as ComposerSendsDeps);
    return null;
  }
  renderToStaticMarkup(createElement(Composer));
  return { actions, sent, shown };
}

it("escapes leading / and ! triggers (with optional leading whitespace) and leaves others unchanged", () => {
  expect(compose.escapeLeadingChatTrigger("/clear")).toBe("./clear");
  expect(compose.escapeLeadingChatTrigger("!cmd")).toBe(".!cmd");
  expect(compose.escapeLeadingChatTrigger("/")).toBe("./");
  expect(compose.escapeLeadingChatTrigger("  /clear")).toBe(".  /clear");
  expect(compose.escapeLeadingChatTrigger("  !ls -la")).toBe(".  !ls -la");
  expect(compose.escapeLeadingChatTrigger("@a/b")).toBe("@a/b");
  expect(compose.escapeLeadingChatTrigger("1/2")).toBe("1/2");
  expect(compose.escapeLeadingChatTrigger("hello /world")).toBe("hello /world");
});

it("activeTrigger disables / popup while keeping $ skill and @ file triggers intact", () => {
  expect(activeTrigger("/clear", 6)).toBeNull();
  expect(activeTrigger("/", 1)).toBeNull();
  expect(activeTrigger("x /foo", 6)).toBeNull();
  expect(activeTrigger("$skill", 6, { skills: true })).toEqual({ kind: "slash", prefix: "$", query: "skill", start: 0, end: 6 });
  expect(activeTrigger("@src/app.ts", 11)).toEqual({ kind: "file", query: "src/app.ts", start: 0, end: 11 });
  expect(activeTrigger("check @README", 13)).toEqual({ kind: "file", query: "README", start: 6, end: 13 });
});

it("composerDelivery sends immediately when working and does not send immediately when blocked", () => {
  expect(compose.composerDelivery("claude", "working")).toBe("immediate");
  expect(compose.composerDelivery("codex", "working")).toBe("immediate");
  expect(compose.composerDelivery("claude", "blocked", false)).not.toBe("immediate");
  expect(compose.composerDelivery("claude", "blocked", true)).not.toBe("immediate");
});

it("rejects blocked/answering/heldByOpenQueue/stillOpen with 0 bytes sent and preserves draft", async () => {
  const pane = "s211-guard", key = composerDraftKey(paneStorageId("local", pane));
  composerDrafts.set(key, "/clear", "replace");
  try {
    const blocked = makeSends(pane, { ok: true }, { agentStatus: "blocked" });
    expect(await blocked.actions.composerSend("/clear")).toBe(compose.submitNote("agent_blocked", ""));
    expect(blocked.sent).toEqual([]);
    expect(composerDrafts.read(key).text).toBe("/clear");

    const prompt = { id: "p1", kind: "choice", title: "Pick", options: [{ index: 0, label: "Yes" }] } as unknown as InteractivePrompt;
    const answering = makeSends(pane, { ok: true }, { answering: prompt });
    expect(typeof await answering.actions.composerSend("/clear", "/clear")).toBe("string");
    expect(answering.sent).toEqual([]);
    expect(composerDrafts.read(key).text).toBe("/clear");

    const queued = makeSends(pane, { ok: true }, { heldByOpenQueue: true });
    expect(typeof await queued.actions.composerSend("/clear")).toBe("string");
    expect(queued.sent).toEqual([]);
    expect(composerDrafts.read(key).text).toBe("/clear");

    const open = { pane, agent: "claude", command: "/config", named: true, history: undefined };
    const stillOpen = makeSends(pane, { ok: true }, { stillOpenRef: { current: open }, readVisibleAnsi: async () => ({ text: "still open screen" }), inputRowNow: () => "gone" });
    expect(await stillOpen.actions.composerSend("/clear")).toMatchObject({ note: "still open: /config" });
    expect(stillOpen.sent).toEqual([]);
    expect(composerDrafts.read(key).text).toBe("/clear");
  } finally { composerDrafts.set(key, "", "replace"); }
});

it("escapes leading trigger consistently and reconciles waiting bubble when ./clear arrives", async () => {
  const pane = "s211-send", key = composerDraftKey(paneStorageId("local", pane)), wKey = waitingKey("local", pane);
  composerDrafts.set(key, "/clear", "replace");
  try {
    const ok = makeSends(pane, { ok: true }, { agentStatus: "working" });
    expect(await ok.actions.composerSend("/clear")).toBe(true);
    expect(ok.sent).toEqual([{ text: "./clear", delivery: "immediate" }]);
    expect(ok.shown).toEqual(["./clear"]);
    expect(currentWaitingSends(wKey).map((item) => item.text)).toEqual(["./clear"]);

    const turn: ConversationTurn = { role: "user", ts: new Date(Date.now() + 1000).toISOString(), parts: [{ kind: "text", text: "./clear" }] };
    settleWaitingSends(wKey, [turn], Date.now() + 1000, true);
    expect(currentWaitingSends(wKey)).toEqual([]);

    const refused = makeSends(pane, { ok: false, code: "input_draft", message: "draft" }, { agentStatus: "idle" });
    expect(typeof await refused.actions.composerSend("!ls")).toBe("string");
    expect(refused.sent).toEqual([{ text: ".!ls", delivery: "immediate" }]);
    expect(composerDrafts.read(key).text).toBe("/clear");
  } finally { forgetWaitingSends(wKey); composerDrafts.set(key, "", "replace"); }
});

it("I-669 ② & ⑤: forwards sendAnyway to waiting sends and uses agentDisplayLabel across 4 languages", async () => {
  const { setCurrentLanguage } = await import("./i18n.ts");
  try {
    for (const lang of ["en", "zh", "ja", "ko"] as const) {
      setCurrentLanguage(lang);
      expect(compose.submitNote("input_draft", "x", "codex")).toContain("Codex");
      expect(compose.submitNote("input_draft", "x", "codex")).not.toContain("Claude Code");
      const draftNote = compose.draftSendNote({ note: "x", anyway: true }, "fix the tests", "codex");
      expect(typeof draftNote).toBe("string");
      expect(draftNote as string).toContain("Codex");
      expect(draftNote as string).not.toContain("Claude Code");
      expect(compose.submitNote("input_draft", "x", "claude")).toContain("Claude Code");
      expect(compose.submitNote("input_draft", "x", "")).toContain("Claude Code");
      expect(compose.submitNote("input_draft", "x", "hermes")).toContain("Hermes");
    }
  } finally { setCurrentLanguage("en"); }

  const pane = "s217-anyway", wKey = waitingKey("local", pane);
  try {
    const ok = makeSends(pane, { ok: true }, { agentStatus: "idle" });
    expect(await ok.actions.composerSend("follow up", undefined, true)).toBe(true);
    expect(currentWaitingSends(wKey)[0]?.sendAnyway).toBe(true);
  } finally { forgetWaitingSends(wKey); }
});

it("I-679 ②: submitRefusal with draft replaces Claude Code via agentDisplayLabel and falls back on empty/claude", async () => {
  const { setCurrentLanguage } = await import("./i18n.ts");
  try {
    for (const lang of ["en", "zh"] as const) {
      setCurrentLanguage(lang);
      const codex = compose.submitRefusal("input_draft", "x", "old draft", undefined, "codex");
      expect(codex).toMatchObject({ draft: "old draft" });
      expect((codex as { note: string }).note).toContain("Codex");
      expect((codex as { note: string }).note).not.toContain("Claude Code");

      const agy = compose.submitRefusal("input_draft", "x", "old draft", undefined, "agy");
      expect(agy).toMatchObject({ draft: "old draft" });
      expect((agy as { note: string }).note).toContain("Agy");
      expect((agy as { note: string }).note).not.toContain("Claude Code");

      for (const fallback of ["claude", "", null, undefined] as const) {
        const res = compose.submitRefusal("input_draft", "x", "old draft", undefined, fallback);
        expect(res).toMatchObject({ draft: "old draft" });
        expect((res as { note: string }).note).toContain("Claude Code");
      }
    }
  } finally { setCurrentLanguage("en"); }
});
