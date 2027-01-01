import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { openPage, type Page } from "../lib/page.fixture.ts";
import { replySelectionText } from "./ReplyComments.tsx";

describe("replySelectionText with leftmost time.chat-time", () => {
  let page: Page;
  let savedGlobals: readonly (readonly [string, PropertyDescriptor | undefined])[] = [];

  beforeEach(() => {
    page = openPage();
    // replySelectionText reads the page's Element/NodeFilter classes as globals
    // (the way markdownClipboard.test.ts sets them up); openPage only installs
    // window/document/navigator/getComputedStyle.
    savedGlobals = [
      ["Element", Object.getOwnPropertyDescriptor(globalThis, "Element")],
      ["NodeFilter", Object.getOwnPropertyDescriptor(globalThis, "NodeFilter")],
    ] as const;
    Object.defineProperty(globalThis, "Element", { configurable: true, writable: true, value: page.window.Element });
    Object.defineProperty(globalThis, "NodeFilter", { configurable: true, writable: true, value: page.window.NodeFilter });
  });

  afterEach(async () => {
    for (const [key, descriptor] of savedGlobals) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    await page.close();
  });

  test("clamps selection ending inside time.chat-time back to the markdown text", () => {
    const doc = document;
    const root = doc.createElement("div");
    const turn = doc.createElement("article");
    turn.className = "chat-turn chat-turn-agent";

    const markdown = doc.createElement("div");
    markdown.className = "markdown";
    const paragraph = doc.createElement("p");
    const bodyText = doc.createTextNode("Hello world");
    paragraph.appendChild(bodyText);
    markdown.appendChild(paragraph);

    const meta = doc.createElement("div");
    meta.className = "chat-turn-meta chat-agent-meta";
    const time = doc.createElement("time");
    time.className = "chat-time";
    const timeText = doc.createTextNode("12:01:30");
    time.appendChild(timeText);
    const btn = doc.createElement("button");
    btn.className = "chat-meta-btn";
    btn.textContent = "MD";
    meta.appendChild(time);
    meta.appendChild(btn);

    turn.appendChild(markdown);
    turn.appendChild(meta);
    root.appendChild(turn);
    doc.body.appendChild(root);

    const range = doc.createRange();
    range.setStart(bodyText, 0);
    range.setEnd(timeText, timeText.length);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);

    // happy-dom lays out nothing: drawn(<time>) needs a rect and visible style, as in markdownClipboard.test.ts
    time.style.visibility = "visible";
    Object.defineProperty(time, "getClientRects", { configurable: true, value: () => [new page.window.DOMRect(0, 0, 40, 12)] });

    expect(replySelectionText(selection, root)).toBe("Hello world");
  });

  test("still rejects selection extending into non-button non-time text inside .chat-agent-meta", () => {
    const doc = document;
    const root = doc.createElement("div");
    const turn = doc.createElement("article");
    turn.className = "chat-turn chat-turn-agent";

    const markdown = doc.createElement("div");
    markdown.className = "markdown";
    const bodyText = doc.createTextNode("Hello world");
    markdown.appendChild(bodyText);

    const meta = doc.createElement("div");
    meta.className = "chat-turn-meta chat-agent-meta";
    const extra = doc.createElement("span");
    const extraText = doc.createTextNode("extra");
    extra.appendChild(extraText);
    meta.appendChild(extra);

    turn.appendChild(markdown);
    turn.appendChild(meta);
    root.appendChild(turn);
    doc.body.appendChild(root);

    const range = doc.createRange();
    range.setStart(bodyText, 0);
    range.setEnd(extraText, extraText.length);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);

    expect(replySelectionText(selection, root)).toBeNull();
  });
});
