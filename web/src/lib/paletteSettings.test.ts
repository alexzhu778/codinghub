import { describe, expect, it } from "bun:test";

import { translate } from "./i18n.ts";
import { settingsPageEntries } from "./paletteSettings.ts";
import { codexDragEffective, DEFAULT_SETTINGS, sanitizeSettings, SETTING_SCOPE } from "./settings.ts";
import { resolveHerdrCoreState } from "../components/SettingsAboutPage.tsx";

describe("settingsPageEntries (S230 cleanup)", () => {
  it("omits dead memory page and removed openai-key section", () => {
    const entries = settingsPageEntries((key, vars) => translate("en", key, vars));
    expect(entries.some((e) => (e.id as string) === "memory")).toBe(false);
    expect(entries.some((e) => e.section === "openai-key")).toBe(false);
  });
});

describe("resolveHerdrCoreState (real /api/health contract from crates/codinghub-ovisd/src/routes/system.rs)", () => {
  it("reports running + version and restores Keep the last screen toggle when herdr.ok is true", () => {
    // Exact JSON shape emitted by codinghub-ovisd GET /api/health on Ok(val)
    const health = {
      ok: true,
      herdr: {
        ok: true,
        version: "0.1.21",
        core: "herdr-core",
        attachable: true,
      },
    };
    const resolved = resolveHerdrCoreState({ herdrHealth: health.herdr, core: null, runtime: "herdr-core", version: health.herdr.version });
    expect(resolved.status).toBe("running");
    expect(resolved.version).toBe("0.1.21");
    expect(resolved.onCore).toBe(true);
    expect(resolved.showRestoreScreen).toBe(true);
    expect(resolved.error).toBeNull();
  });

  it("reports not_running with error when herdr.ok is false", () => {
    // Exact JSON shape emitted by codinghub-ovisd GET /api/health on Err(err)
    const health = {
      ok: true,
      herdr: {
        ok: false,
        version: null,
        core: null,
        attachable: false,
        error: "connection refused",
      },
    };
    const resolved = resolveHerdrCoreState({ herdrHealth: health.herdr, core: null, runtime: "herdr", version: null });
    expect(resolved.status).toBe("not_running");
    expect(resolved.error).toBe("connection refused");
    expect(resolved.showRestoreScreen).toBe(false);
  });

  it("reports unavailable when /api/health has not responded", () => {
    const resolved = resolveHerdrCoreState({ herdrHealth: null, core: null, runtime: null, version: null });
    expect(resolved.status).toBe("unavailable");
    expect(resolved.showRestoreScreen).toBe(false);
  });
});

describe("runtime & about i18n in ja/ko", () => {
  it("localizes runtime status and about version in Japanese and Korean", () => {
    expect(translate("ja", "runtime.running")).toBe("実行中");
    expect(translate("ja", "runtime.notRunning")).toBe("停止中");
    expect(translate("ja", "runtime.unavailable")).toBe("取得不可");
    expect(translate("ja", "about.version", { version: "1.0.0" })).toContain("バージョン 1.0.0");

    expect(translate("ko", "runtime.running")).toBe("실행 중");
    expect(translate("ko", "runtime.notRunning")).toBe("실행 중이 아님");
    expect(translate("ko", "runtime.unavailable")).toBe("확인 불가");
    expect(translate("ko", "about.version", { version: "1.0.0" })).toContain("버전 1.0.0");
  });
});

describe("S230 settings migrations (voiceEngine & codexDrag)", () => {
  it("migrates legacy voiceEngine='server' to 'browser' without disturbing other settings", () => {
    const sanitized = sanitizeSettings({ voiceEngine: "server", terminalFontSize: 18, voiceLanguage: "ja-JP" });
    expect(sanitized.voiceEngine).toBe("browser");
    expect(sanitized.terminalFontSize).toBe(18);
    expect(sanitized.voiceLanguage).toBe("ja-JP");
  });

  it("defaults Codex drag on via codexDragDisabled, ignores legacy codexDrag=false, and falls back when clipboard cannot write", () => {
    expect(DEFAULT_SETTINGS.codexDragDisabled).toBe(false);
    expect(SETTING_SCOPE.codexDragDisabled).toBe("device");
    expect(sanitizeSettings({ codexDrag: false }).codexDragDisabled).toBe(false);
    expect(codexDragEffective(sanitizeSettings({ codexDrag: false }), true)).toBe(true);
    expect(codexDragEffective(sanitizeSettings({ codexDragDisabled: true }), true)).toBe(false);
    expect(codexDragEffective(sanitizeSettings({ codexDragDisabled: false }), false)).toBe(false);
  });
});
