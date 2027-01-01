/**
 * Chinese for the settings keys of Settings → Appearance's agent rows: the rest of the settings part
 * (./settings.zh.ts), kept apart so each file stays short. All these files are the one settings
 * part, so a key lives in only one of them; ./settings.zh.ts's header lists the settings files and the register.
 */
export const SETTINGS_AGENTS_ZH: Record<string, string> = {
  "Base16 YAML or dark/light JSON": "Base16 YAML 或深色/浅色 JSON",
  "Links that open outside this tab reuse one browser tab and do not open a new one each time.": "在此标签页外部打开的链接会复用同一个浏览器标签页，不会每次都新建标签页。",
  "On this device, a drag in a Codex pane goes to Codex, which selects through its whole history and scrolls while the drag is held past the edge. Shift+drag (Option+drag on a Mac) still selects and copies in CodingHub.": "在此设备上，在 Codex 窗格中拖动会交给 Codex 处理，它会在整个历史记录中选择内容，拖过边缘时会自动滚动。按住 Shift 拖动（在 Mac 上按住 Option 拖动）仍可在 CodingHub 中选择并复制。",
  "The site in that tab can see and navigate this tab.": "该标签页中的网站可以查看并导航当前标签页。",
};
