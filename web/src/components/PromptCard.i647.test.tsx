import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { act, createElement } from "react";
import { openPage, type Page } from "../lib/page.fixture.ts";

import type { InteractivePrompt, PromptAnswer } from "../../shared/protocol.ts";
import { ApiError } from "../lib/api.ts";
import * as machineContext from "../lib/machineContext.tsx";
import * as settingsModule from "../lib/settings.ts";
import { clearPersistedPromptError, PromptCard } from "./PromptCard.tsx";

const CHANGED_MSG = "The question on screen changed; check it and answer again.";
const UNCONFIRMED_MSG = "OpenCode did not confirm the answer. Check the question before sending again.";

const makePrompt = (id: string): InteractivePrompt => ({
  id,
  agent: "claude",
  kind: "approval",
  title: "Allow command?",
  question: `Allow command (${id})?`,
  body: null,
  options: [
    { label: "Yes", description: null },
    { label: "No", description: null },
  ],
  multi_select: false,
  custom_option_index: null,
});

let page: Page;
let answerSpy: ReturnType<typeof spyOn<typeof machineContext, "useMachineApi">>;
let settingsSpy: ReturnType<typeof spyOn<typeof settingsModule, "useSettings">>;

beforeEach(() => {
  clearPersistedPromptError();
  page = openPage();
  settingsSpy = spyOn(settingsModule, "useSettings").mockReturnValue({
    settings: settingsModule.DEFAULT_SETTINGS,
    resolvedLanguage: "en",
  } as ReturnType<typeof settingsModule.useSettings>);
});

afterEach(async () => {
  await page.render(null);
  await page.close();
  answerSpy?.mockRestore();
  settingsSpy.mockRestore();
  clearPersistedPromptError();
});

const options = () => [...page.container.querySelectorAll<HTMLButtonElement>('button[class^="prompt-card-option"]')];
const alerts = () => [...page.container.querySelectorAll('[role="alert"]')];

describe("persisted prompt error across PromptCard remounts (I-647)", () => {
  it.each([
    ["409 prompt_changed", new ApiError("changed", 409, "prompt_changed", "prompt_changed"), CHANGED_MSG],
    ["400 invalid_answer", new ApiError("invalid", 400, "invalid_answer", "invalid_answer"), CHANGED_MSG],
    ["reply_unconfirmed", new ApiError("unconfirmed", 502, "reply_unconfirmed", "reply_unconfirmed"), UNCONFIRMED_MSG],
  ] as const)("persists %s across key remount for the same paneId", async (_name, apiError, expectedText) => {
    let changedCalls = 0;
    const sent: PromptAnswer[] = [];
    answerSpy = spyOn(machineContext, "useMachineApi").mockReturnValue({
      answerPanePrompt: async (answer: PromptAnswer) => {
        sent.push(answer);
        if (answer.prompt_id === "p1") throw apiError;
      },
    } as ReturnType<typeof machineContext.useMachineApi>);

    const renderCard = (key: number, paneId: string, promptId: string) =>
      page.render(createElement(PromptCard, {
        key,
        paneId,
        prompt: makePrompt(promptId),
        onPromptChanged: () => { changedCalls += 1; },
        onAnswered: () => {},
      }));

    await renderCard(1, "w1:p1", "p1");
    await act(async () => { options()[0]!.click(); });

    expect(changedCalls).toBe(1);
    expect(alerts()).toHaveLength(1);
    expect(alerts()[0]!.textContent).toContain(expectedText);

    // Parent remounts PromptCard with a new key and refreshed prompt id for the same paneId.
    await renderCard(2, "w1:p1", "p2");
    expect(alerts()).toHaveLength(1);
    expect(alerts()[0]!.textContent).toContain(expectedText);
    expect(page.container.querySelectorAll("button.prompt-card-retry")).toHaveLength(0);
  });

  it("clears the persisted error when the user clicks an option on the remounted card and succeeds", async () => {
    let answered = 0;
    answerSpy = spyOn(machineContext, "useMachineApi").mockReturnValue({
      answerPanePrompt: async (answer: PromptAnswer) => {
        if (answer.prompt_id === "p1") {
          throw new ApiError("changed", 409, "prompt_changed", "prompt_changed");
        }
      },
    } as ReturnType<typeof machineContext.useMachineApi>);

    await page.render(createElement(PromptCard, {
      key: 1, paneId: "w1:p2", prompt: makePrompt("p1"), onPromptChanged: () => {}, onAnswered: () => { answered += 1; },
    }));
    await act(async () => { options()[0]!.click(); });

    await page.render(createElement(PromptCard, {
      key: 2, paneId: "w1:p2", prompt: makePrompt("p2"), onPromptChanged: () => {}, onAnswered: () => { answered += 1; },
    }));
    expect(alerts()).toHaveLength(1);

    await act(async () => { options()[1]!.click(); });
    expect(alerts()).toHaveLength(0);
    expect(answered).toBe(1);

    // A later remount on the same paneId must not resurrect the cleared error.
    await page.render(createElement(PromptCard, {
      key: 3, paneId: "w1:p2", prompt: makePrompt("p3"), onPromptChanged: () => {}, onAnswered: () => {},
    }));
    expect(alerts()).toHaveLength(0);
  });

  it("does not leak the error to a different paneId and drops entries after 8s TTL", async () => {
    const nowSpy = spyOn(Date, "now");
    let now = 1_000_000;
    nowSpy.mockImplementation(() => now);
    try {
      answerSpy = spyOn(machineContext, "useMachineApi").mockReturnValue({
        answerPanePrompt: async () => {
          throw new ApiError("changed", 409, "prompt_changed", "prompt_changed");
        },
      } as ReturnType<typeof machineContext.useMachineApi>);

      await page.render(createElement(PromptCard, {
        key: 1, paneId: "w1:pA", prompt: makePrompt("p1"), onPromptChanged: () => {}, onAnswered: () => {},
      }));
      await act(async () => { options()[0]!.click(); });
      expect(alerts()).toHaveLength(1);

      // Different paneId must not inherit the error.
      await page.render(createElement(PromptCard, {
        key: 2, paneId: "w1:pB", prompt: makePrompt("p2"), onPromptChanged: () => {}, onAnswered: () => {},
      }));
      expect(alerts()).toHaveLength(0);

      // Same paneId past TTL (> 8_000 ms) must not display the expired error.
      now += 8_001;
      await page.render(createElement(PromptCard, {
        key: 3, paneId: "w1:pA", prompt: makePrompt("p3"), onPromptChanged: () => {}, onAnswered: () => {},
      }));
      expect(alerts()).toHaveLength(0);
    } finally {
      nowSpy.mockRestore();
    }
  });
});
