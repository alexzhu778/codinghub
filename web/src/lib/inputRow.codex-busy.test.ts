import { describe, expect, test } from "bun:test";
import { inputRowState } from "./inputRow.ts";
import { verifyRealInputRow } from "./terminalResync.ts";
import { screenFromAnsi, typedDraft } from "../../shared/input-row.ts";

const CODEX_BUSY_EMPTY = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project\n\n\n\u203a Write numbers 1 to 60 one per line with English words, no tools\n\n\n\u2022 one\n  two\n  three\n  four\n  five\n  six\n  seven\n  eight\n  nine\n  ten\n  eleven\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\u203a Ask Codex to do anything\n\n  GPT-6.2 Sol low \u00b7 ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project \u00b7 Write numbers 1 to 60 one per line with\n  English words, no t\u2026\n  \u2190 for agents \u00b7 esc to interrupt                                                                             \u26a0 2 warnings \u00b7 f2 to view\n";
const CODEX_IDLE_EMPTY = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project\n\n  To get started, describe a task or try one of these commands:\n\n  /init - create an AGENTS.md file with instructions for Codex\n  /status - show current session configuration\n  /permissions - choose what Codex is allowed to do\n  /model - choose what model and reasoning effort to use\n  /review - review any changes and find issues\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n  Local  ^x b cycle\n\n  Your 2026 Codex Recap\n\n\u203a Watch now\n  Don\u2019t ask again for 2026\n\n  \u2191\u2193 choose \u00b7 enter select \u00b7 esc dismiss \u00b7 type to continue\n\n\n\u203a Ask Codex to do anything\n\n  GPT-6.2 Sol low \u00b7 ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project\n  \u2190 for agents \u00b7 ? for shortcuts                                                                              \u26a0 2 warnings \u00b7 f2 to view\n";
const CODEX_BUSY_DRAFT = "\u203a Write numbers 1 to 60 one per line with English words, no tools\n  twenty-two\n  twenty-three\n  twenty-four\n  twenty-five\n  twenty-six\n  twenty-seven\n  twenty-eight\n  twenty-nine\n  thirty\n  thirty-one\n  thirty-two\n  thirty-three\n  thirty-four\n  thirty-five\n  thirty-six\n  thirty-seven\n  thirty-eight\n  thirty-nine\n  forty\n  forty-one\n  forty-two\n  forty-three\n  forty-four\n  forty-five\n  forty-six\n  forty-seven\n  forty-eight\n  forty-nine\n  fifty\n  fifty-one\n  fifty-two\n  fifty-three\n  fifty-four\n  fifty-five\n  fifty-six\n  fifty-seven\n  fifty-eight\n  fifty-nine\n  sixty\n\n  Worked for 6s \u2022 4:43 AM\n\n\n\u203a draftb\n\n  GPT-6.2 Sol low \u00b7 ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project \u00b7 List numbers one per line\n                                                                                                              \u26a0 2 warnings \u00b7 f2 to view\n";
const CODEX_IDLE_DRAFT = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project\n\n  To get started, describe a task or try one of these commands:\n\n  /init - create an AGENTS.md file with instructions for Codex\n  /status - show current session configuration\n  /permissions - choose what Codex is allowed to do\n  /model - choose what model and reasoning effort to use\n  /review - review any changes and find issues\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n  Local  ^x b cycle\n\n  Your 2026 Codex Recap\n\n\u203a Watch now\n  Don\u2019t ask again for 2026\n\n  \u2191\u2193 choose \u00b7 enter select \u00b7 esc dismiss \u00b7 type to continue\n\n\n\u203a drafti\n\n  GPT-6.2 Sol low \u00b7 ~/tmp/codinghub-test/s211-c2049x-codex-rel3-1798490566-1657647/project\n                                                                                                              \u26a0 2 warnings \u00b7 f2 to view\n";

describe("Codex busy empty box (C2064 Item 6)", () => {
  test("real codex-busy-empty.txt fixture with dim placeholder is ready via inputRowState and verifyRealInputRow; raw plain text is not typedDraft", async () => {
    const rawBusyEmpty = CODEX_BUSY_EMPTY;
    const dimBusyEmpty = rawBusyEmpty.replace("› Ask Codex to do anything", "› \u001b[2mAsk Codex to do anything\u001b[22m");
    const rawIdleEmpty = CODEX_IDLE_EMPTY;
    const dimIdleEmpty = rawIdleEmpty.replace("› Ask Codex to do anything", "› \u001b[2mAsk Codex to do anything\u001b[22m");
    const busyDraft = CODEX_BUSY_DRAFT;
    const idleDraft = CODEX_IDLE_DRAFT;

    expect(inputRowState("codex", screenFromAnsi(dimBusyEmpty))).toBe("ready");
    expect(await verifyRealInputRow({ paneId: "p1", agent: "codex", readVisibleAnsi: async () => ({ text: dimBusyEmpty }) })).toBe("ready");
    expect(typedDraft("codex", screenFromAnsi(dimBusyEmpty))).toBe(false);
    expect(typedDraft("codex", screenFromAnsi(rawBusyEmpty))).toBe(false);
    expect(inputRowState("codex", screenFromAnsi(dimIdleEmpty))).toBe("ready");
    expect(typedDraft("codex", screenFromAnsi(rawIdleEmpty))).toBe(false);

    // Negative cases: draft, draft with busy footer, choice menu, numbered approval, (y/n) confirm, no footer
    expect(inputRowState("codex", screenFromAnsi(busyDraft))).toBe("draft");
    expect(typedDraft("codex", screenFromAnsi(busyDraft))).toBe(true);
    expect(inputRowState("codex", screenFromAnsi(idleDraft))).toBe("draft");
    expect(typedDraft("codex", screenFromAnsi(idleDraft))).toBe(true);

    const busyDraftWithHint = [
      "› draftb",
      "",
      "  GPT-6.2 Sol low · ~/tmp/project",
      "  ← for agents · esc to interrupt",
    ].join("\n");
    const busyChoice = [
      "› Allow once",
      "  Always allow",
      "  ↑↓ choose · enter select · esc dismiss",
      "  ← for agents · esc to interrupt",
    ].join("\n");
    const busyApproval = [
      "› 1. Yes, run command",
      "  2. No",
      "  ← for agents · esc to interrupt",
    ].join("\n");
    const busyConfirmYN = [
      "› Allow command? (y/n)",
      "  ← for agents · esc to interrupt",
    ].join("\n");
    const busyNoFooter = [
      "› \u001b[2mAsk Codex to do anything\u001b[22m",
      "",
      "  GPT-6.2 Sol low · ~/tmp/project",
    ].join("\n");

    expect(inputRowState("codex", screenFromAnsi(busyDraftWithHint))).toBe("draft");
    expect(inputRowState("codex", screenFromAnsi(busyChoice))).toBe("gone");
    expect(inputRowState("codex", screenFromAnsi(busyApproval))).toBe("gone");
    expect(inputRowState("codex", screenFromAnsi(busyConfirmYN))).toBe("draft");
    expect(inputRowState("codex", screenFromAnsi(busyNoFooter))).toBe("covered");
  });
});
