import { afterEach, beforeEach, expect, it, mock, spyOn } from "bun:test";
import { act } from "react";
import { openPage, type Page } from "../lib/page.fixture.ts";
import { Composer, type ComposerProps } from "./Composer.tsx";
import * as settingsModule from "../lib/settings.ts";
import * as commandsModule from "../lib/usePaneCommands.ts";
import * as usageModule from "../lib/usage.ts";
import * as voiceModule from "./VoiceInput.tsx";
import * as facesModule from "../lib/fontFaces.ts";
import { composerDrafts } from "../lib/composerDraft.ts";
import { paneLifetimes } from "../lib/paneLifetime.ts";
import type { SlashCommand } from "../../shared/protocol.ts";

const pane = "bare-pick-pane", draftKey = `ovis:composer-draft:${pane}`;
const globals = ["requestAnimationFrame", "cancelAnimationFrame"];
const saved = new Map<string, PropertyDescriptor | undefined>();
const COMMANDS: SlashCommand[] = [
  { name: "new", description: "a built-in without an argument", source: "builtin" },
  { name: "rename", description: "a built-in with an argument", source: "builtin" },
  { name: "hello", description: "a project command", source: "project" },
  // a server command OpenCode's catalog marks builtin, which its own menu only types
  { name: "review", description: "a server command", source: "builtin" },
  { name: "skill:shared", description: "a namespaced skill", source: "user" },
];
let page: Page;

beforeEach(() => {
  page = openPage("https://ovis.test/");
  for (const [key, value] of Object.entries({ ResizeObserver: page.window.ResizeObserver, HTMLElement: page.window.HTMLElement, Event: page.window.Event, CustomEvent: page.window.CustomEvent })) {
    saved.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  for (const key of globals) saved.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
  const values: Record<string, unknown> = {
    requestAnimationFrame: () => 1,
    cancelAnimationFrame: () => {},
  };
  for (const key of globals) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value: values[key] });
  const data = new Map<string, string>();
  spyOn(paneLifetimes.paneStorage, "getItem").mockImplementation((key) => data.get(key) ?? null);
  spyOn(paneLifetimes.paneStorage, "setItem").mockImplementation((key, value) => { data.set(key, value); });
  spyOn(paneLifetimes.paneStorage, "removeItem").mockImplementation((key) => { data.delete(key); });
  spyOn(settingsModule, "useSettings").mockImplementation(() => ({ settings: { ...settingsModule.DEFAULT_SETTINGS, showUsage: false }, resolvedLanguage: "en" }) as ReturnType<typeof settingsModule.useSettings>);
  spyOn(commandsModule, "usePaneCommands").mockReturnValue(COMMANDS);
  spyOn(usageModule, "useUsage").mockReturnValue({ report: null } as ReturnType<typeof usageModule.useUsage>);
  spyOn(facesModule, "useFacesArrived").mockReturnValue(0);
  spyOn(voiceModule, "useDictation").mockReturnValue({ shown: false, voice: { state: "idle" }, forget() {} } as unknown as ReturnType<typeof voiceModule.useDictation>);
  composerDrafts.set(draftKey, "", "replace");
});

afterEach(async () => {
  await page.close();
  composerDrafts.set(draftKey, "", "replace");
  mock.restore();
  for (const [key, descriptor] of saved) {
    if (descriptor) Object.defineProperty(globalThis, key, descriptor);
    else Reflect.deleteProperty(globalThis, key);
  }
  saved.clear();
});

const box = () => page.one<HTMLTextAreaElement>("textarea.composer-text");
async function type(value: string): Promise<void> {
  await page.type(box(), value);
}
async function enter(): Promise<void> {
  await act(async () => {
    const field = box();
    const event = new page.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true, keyCode: 13 });
    Reflect.apply(field.dispatchEvent, field, [event]);
  });
}

async function pickAndSend(agent: string, typed: string, then?: string): Promise<unknown[]> {
  const sent: unknown[][] = [];
  const props: ComposerProps = { paneId: pane, agent, agentStatus: "idle", connected: true, autoFocus: false, onSend: (...args) => { sent.push(args); return true; }, onAbort() {}, onUploadImage: async () => "" };
  await page.render(<Composer {...props} />);
  await type(typed);
  expect(page.container.querySelectorAll('button[role="option"]').length).toBe(0);
  await enter();
  if (then !== undefined) await type(then);
  await enter();
  return sent.map((call) => call[0]);
}

it("sends a leading slash command directly without opening a slash picker (OpenCode built-in)", async () => {
  expect(await pickAndSend("opencode", "/ne")).toEqual(["/ne"]);
});

it.each([
  // D-137: slash popup is disabled in chat composer, so Enter sends the typed slash text directly without picking
  ["an OpenCode project command", "opencode", "/hel", "/hel"],
  ["an OpenCode built-in that takes an argument", "opencode", "/ren", "/ren"],
  ["an OpenCode server command marked builtin", "opencode", "/rev", "/rev"],
  ["another agent's built-in", "claude", "/ne", "/ne"],
])("sends %s directly without slash completion", async (_name, agent, typed, expected) => {
  expect(await pickAndSend(agent, typed)).toEqual([expected]);
});

it.each([
  ["pi", 0],
  ["gentle-shell", 0],
  ["opencode", 0],
])("keeps the slash menu closed past `/skill:` for %s under D-137", async (agent, rows) => {
  await page.render(<Composer paneId={pane} agent={agent} agentStatus="idle" connected autoFocus={false} onSend={() => true} onAbort={() => {}} onUploadImage={async () => ""} />);
  await type("/skill:");
  expect(page.container.querySelectorAll('button[role="option"]').length).toBe(rows);
});

it("sends typed slash text and subsequent edited text as typed, trailing space and all", async () => {
  expect(await pickAndSend("opencode", "/ne", "/new  ")).toEqual(["/ne", "/new  "]);
  await page.render(null);
  const sent: unknown[][] = [];
  await page.render(<Composer paneId={pane} agent="opencode" agentStatus="idle" connected autoFocus={false} onSend={(...args) => { sent.push(args); return true; }} onAbort={() => {}} onUploadImage={async () => ""} />);
  await type("/new ");
  await enter();
  expect(sent.map((call) => call[0])).toEqual(["/new "]);
});

it("sends repeated leading slash texts as typed without lingering pick state", async () => {
  const sent: unknown[][] = [];
  await page.render(<Composer paneId={pane} agent="opencode" agentStatus="idle" connected autoFocus={false} onSend={(...args) => { sent.push(args); return true; }} onAbort={() => {}} onUploadImage={async () => ""} />);
  await type("/ne");
  await enter();
  await enter();
  await type("/new ");
  await enter();
  expect(sent.map((call) => call[0])).toEqual(["/ne", "/new "]);
});
