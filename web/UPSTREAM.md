# Upstream (web/)

- Baseline tag: `v0.5.16`
- Upstream source: <https://github.com/ovis-sh/ovis>
- Snapshot branch: `upstream/ovis-web` (`b73b100`, pristine subset snapshot), merged into `main` with `--no-ff`.

`web/` is a frontend-only subset of that release. CodingHub changes are layered only at the
registered seam points below; upstream code stays in place behind `HIDE_UPSTREAM` gates and the
`web/src/codinghub/slots/` stubs. `web/LICENSE` and `web/THIRD_PARTY_NOTICES.md` are unchanged,
and `web/bun.lock` must never be rewritten by hand.

## Included subset

Directories and root files:

- `src/` — the browser client (components, lib, assets, fonts, styles, entry points).
- `shared/` — protocol and pure-logic modules shared with the server, including
  `shared/vendor/paseo-e2ee/` (built for declarations by `codinghub:check`, excluded from the app project).
- `public/` — static assets shipped with the client (icons, manifest, favicon, service-worker script).
- `patches/` — `patchedDependencies` patches named by `package.json`.
- Root files: `index.html`, `package.json`, `bun.lock`, `bunfig.toml`, `vite.config.ts`,
  `tsconfig.json`, `tsconfig.tools.json`, `LICENSE`, `THIRD_PARTY_NOTICES.md`.

`scripts/` (11 files, each included because the build, the typecheck or the tests reach it):

- `scripts/compressed-assets.ts` — Vite plugin compressing built assets.
- `scripts/generate-themes.ts` — generates the committed theme outputs the client imports.
- `scripts/pdfjs-assets.ts` — Vite plugin emitting the pdf.js worker/wasm assets.
- `scripts/service-worker-build.ts` — Vite plugin stamping the service-worker script at build time.
- `scripts/shell-build.ts` — the `--mode shell` Vite plugin (hosted-shell build).
- `scripts/source-scan.ts` — source-reading helpers used by the convention tests.
- `scripts/test-dom.ts` — `bun test` preload giving react-dom a happy-dom document.
- `scripts/test-languages.ts` — `bun test` preload loading every UI dictionary.
- `scripts/theme-bootstrap-build.ts` — Vite plugin emitting the blocking theme boot script.
- `scripts/typecheck.ts` — upstream typecheck driver (vendor declarations, then `tsc`).
- `scripts/vendor-paseo.ts` — file list/copy logic for the vendored paseo-e2ee sources.

Not included: the server, relay, site, app shells, telemetry and TUI trees. Upstream tests that
can only run against those missing trees are registered in `codinghub-test-skips.json`, never deleted.

## Upgrade steps

1. Refresh the pristine snapshot on branch `upstream/ovis-web` from the new upstream tag.
2. Merge it three-way into `main` (`merge --no-ff`); re-apply the seam points below by hand where
   the merge cannot (the slot calls, gates and brand/assets are CodingHub's, not upstream's).
3. Run `codinghub:check`; it must build the vendor declarations, typecheck, run the CodingHub
   seam tests and run every non-skipped upstream unit test.

All `bun` commands use `"$HOME/.bun/bin/bun"` (the system bun is too old for `bun.lock`).

## Seam points

Every marker in code is `CODINGHUB-SEAM: <id>` in the comment syntax of its file
(`//` in TS/TSX, `<!-- -->` in HTML, `#` in TOML). `src/codinghub/seams.test.ts` asserts this
table and the code markers name exactly the same ids.

| ID | File | Description |
| --- | --- | --- |
| CH-01 | `web/src/lib/i18n.ts` | `translate()` checks the CodingHub dictionary first, then the upstream dictionary, interpolates, then applies `renameBrandText()`. |
| CH-02 | `web/src/App.tsx` | The `locked` branch renders `<CodingHubGate onUnlocked={unlock} />` instead of the upstream access gate. |
| CH-03 | `web/src/App.tsx` | The application root return is wrapped in `<CodingHubRoot>...</CodingHubRoot>`. |
| CH-04 | `web/src/App.tsx` | `APP_TITLE`, `SidebarBrand`, `Brand` and the drawer-head mark use `web/src/codinghub/brand/` assets with alt/title `CodingHub`. |
| CH-05 | `web/src/App.tsx` | Hosted-account menu items and the upstream relay prompt are hidden by `HIDE_UPSTREAM.hostedAccount` / `HIDE_UPSTREAM.relay` (upstream code retained). |
| CH-06 | `web/src/App.tsx` | `MachineSidebar` `footerStart` is `<>{setupRow}<CodingHubSidebarStatus /></>`. |
| CH-07 | `web/src/App.tsx` | `lock()` calls `await codinghubSignOut()` then `await loadHealth()`; `endSignIn` is no longer called. |
| CH-08 | `web/src/App.tsx` | `PaneCanvas` receives `paneViewOf={(item) => (slotPeek !== null && item.pane_id === pane?.pane_id ? "terminal" : lensOf(item))}`. |
| CH-09 | `web/src/components/PaneCanvas.tsx` | Optional `paneViewOf` prop (default `"terminal"`); each pane section mounts `CodingHubPaneOverlay` and its frame head mounts `CodingHubPaneHead`. |
| CH-10 | `web/src/components/SettingsDevicesPage.tsx` | "Add a connection" opens `CodingHubPairingSheet`; relay orbit, hosted-account groups, upstream device panel, remote-PC groups, relay rows/controls and the Portal/Tailscale/SSH dialog are hidden by `HIDE_UPSTREAM` (entries sealed, upstream code retained; SignOutRow and This device stay). |
| CH-11 | `web/src/pwa.ts` | Phase 1 early-exits before any Service Worker registration (`navigator.serviceWorker.register` is not called). |
| CH-12 | `web/index.html` | Title, description, `og:*`, `apple-mobile-web-app-title` and boot copy say `CodingHub`; the `ovis.sh` external image link is removed. |
| CH-13 | `web/bunfig.toml` | The `./scripts/test-herdr.ts` preload (not in this subset) is dropped; only `test-dom.ts` and `test-languages.ts` remain. |
| CH-14 | `web/src/lib/i18n/language.ts` | `DICTIONARY_META` is renamed to `"codinghub-dictionaries"` so built `dist/index.html` contains zero `Ovis` strings (case-insensitive). |
| CH-15 | `web/src/components/SettingsDevicesPage.tsx` | Embeds `CodingHubDeviceList` directly inside `Settings → PCs & devices` so allowlisted devices are visible and revocable without opening the pairing sheet. |
| CH-16 | `web/src/components/MachineSidebar.tsx` | Replaces upstream `pcRows` and `agentList` with `CodingHubSidebar` while keeping the upstream filter input, footer and drawer shell. |
| CH-17 | `web/src/components/NewSessionDialog.tsx` | Accepts optional `{ directory, lockDirectory }` props to prefill and lock the target directory when creating a session inside a CodingHub workspace. |
| CH-18 | `web/src/components/SettingsDialog.tsx` | Settings → Agents mounts `<CodingHubRotateSettings watching={auth?.role === "watch"} />` below `<AgentsSettings ... />` for the global session-rotation thresholds. |
| CH-19 | `web/src/components/AgentsSettings.tsx`, `web/src/components/UsageMeters.tsx` | Hides Ovis's Claude status-line installer switch and usage popover offer behind `HIDE_UPSTREAM.ovisStatusline` so CodingHub's own status-line installer does not double-wrap Ovis's wrapper. |
| CH-20 | `web/src/lib/paletteSettings.ts` | `SettingsPageId` and `settingsPageEntries` add `"api-pool"` after `"models"` so the palette can open the API Pool page. |
| CH-21 | `web/src/lib/settingsPages.ts` | `SETTINGS_PAGES` adds `"api-pool"` (`KeyRound`, agents group) after `"models"`. |
| CH-22 | `web/src/components/SettingsDialog.tsx` | Settings renders CodingHub pages for permissions, models, api-pool, usage and agents (keeping the CH-18 rotate settings block) instead of the upstream pages. |
| CH-23 | `web/src/components/MachineSidebar.tsx` | The sidebar footer replaces upstream `UsageMeters` with `CodingHubUsageBar` for the selected pane. When the usage bar renders (S7: `showUsage` on a local machine) it also carries the Settings gear via `onOpenSettings` and the standalone upstream settings button is hidden; otherwise the standalone button stays. |
| CH-24 | `web/src/components/Composer.tsx` | The composer replaces the Ovis `useUsage` / `.composer-usage` block with `CodingHubComposerUsage`, so no usage requests go to ovis-server. |
| CH-25 | `web/src/lib/agentLaunchMode.ts` | Neutralizes Ovis's self-stored launch model/effort/permission defaults on the CodingHub launch paths: `launchDefaults()` returns empty ("follow the default") and `savedPermission()` returns `""`, `launchArgs()` ignores the stored modes and takes permission args from CodingHub's `launch-defaults` via `web/src/codinghub/session/ovisLaunchDefaults.ts` (`codingHubPermissionArgs`, engine full-access flags mirroring `scripts/engines.json`); a model/effort picked in the dialog still applies once, and Ovis's stored settings are never written. |
| CH-26 | `web/src/components/CommandPalette.tsx` | Hides the `new-worktree` / `open-worktree` palette actions behind `HIDE_UPSTREAM.newWorktree` and the Ovis `new` ("New workspace") palette action behind `HIDE_UPSTREAM.ovisNewWorkspace`. |
| CH-27 | `web/src/components/Sidebar.tsx` | Hides the `new-worktree` / `open-worktree` workspace row-menu items behind `HIDE_UPSTREAM.newWorktree` (upstream `WorktreeDialog` retained but unreachable from the sidebar menu). |
| CH-28 | `web/src/components/NewSessionDialog.tsx` | Reads the selected agent's CodingHub default runtime settings via `fetchAgentDefaultRuntimeSettings` and labels the empty model/effort choices `跟随默认（<model> · <thinking>）` (or plain `跟随默认`); the values stay empty so no `--model`/`--effort` is passed unless the user edits them, and Ovis `preferences.json` launch settings are never read or written. |
| CH-29 | `web/src/App.tsx` | Hides the top-bar Ovis `new-workspace-button` (`+` beside the logo) behind `HIDE_UPSTREAM.ovisNewWorkspace` so workspace creation goes through CodingHub's own sidebar button. |
| CH-30 | `web/src/components/MachineSidebar.tsx` | Hides the upstream `machine-new-row` ("New workspace") footer button behind `HIDE_UPSTREAM.ovisNewWorkspace`. |
| CH-31 | `web/src/lib/settings.ts` | Adds the device-scoped `usagePinned` setting (S7): the home usage bar's pinned row keys (`auth:<profileId>[:group]` / `api:<poolId>`), default `[]`, sanitized to non-empty unique strings capped at 3; never shared (`SETTING_SCOPE` is `"device"`, not in `web/shared/preferences.ts`) and never sent to telemetry. |
| CH-32 | `web/src/lib/paletteSettings.ts` | `SettingsPageId` and `settingsPageEntries` add `"github"` after `"api-pool"` so the palette can open the GitHub accounts page. |
| CH-33 | `web/src/lib/settingsPages.ts` | `SETTINGS_PAGES` adds `"github"` (`GitBranch`, agents group) after `"api-pool"`. |
| CH-34 | `web/src/components/SettingsDialog.tsx` | Settings renders `<CodingHubGitHubPage watching={auth?.role === "watch"} />` for the `"github"` page (after `"api-pool"`), with the sidebar label `GitHub`. |
| CH-35 | `web/src/App.tsx` | Ovis update entry points hidden by `HIDE_UPSTREAM.ovisUpdate`: `useUpdates(locked === false && !HIDE_UPSTREAM.ovisUpdate)` (zero `/api/updates` requests) and `<UpdateNotice>` / `<DesktopUpdateNotice>` render only when `!HIDE_UPSTREAM.ovisUpdate`; the command palette carries no update action. |
| CH-36 | `web/src/components/SettingsAboutPage.tsx` | When `HIDE_UPSTREAM.ovisUpdate` is true, About renders no `<PreviewAppUpdate>`, `<HerdrUpdateControls>` or `<UpdateControls>` (no update check/install buttons or status); the version still shows as direct text `Ovis 内核版本 {version}` / `Ovis core {version}` bypassing the brand rename (never via `t()`), instead of the renamed `Running {version}`. |

## PaneCanvas view source

`PaneCanvas` does not decide a pane's view itself. `App.tsx` computes it per slot: `lensOf(item)`
resolves the stored lens for a pane (with the active pane's current `view`), and a non-null
`slotPeek` (from `terminalPeek` via `peekFor`) forces `"terminal"` for the peeked pane. That
result is passed through the `paneViewOf` prop (CH-08); `PaneCanvas` falls back to `"terminal"`
when the prop is absent, and forwards the value to both CodingHub pane slots (CH-09).

## Build configuration and asset replacements

- `web/package.json` — adds the `codinghub:check` script (`bun src/codinghub/check.ts`); name,
  version, repository and dependencies are otherwise upstream (lockfile untouched).
- `web/tsconfig.codinghub.json` — CodingHub typecheck project: extends `tsconfig.json`, includes
  only `src`, `shared` and `vite.config.ts`, excludes `shared/vendor/**` and upstream test files
  that depend on trees not in this subset.
- `web/codinghub-test-skips.json` — upstream unit tests skipped by `codinghub:check`, each entry
  with an explicit `file` and `reason` (subset gaps, disabled Service Worker, or brand/seam renames).
- `web/public/manifest.webmanifest` — `name`/`short_name` are `CodingHub`; the description drops the old brand.
- `web/public/favicon.svg` — replaced with the CodingHub placeholder mark (full PNG/ICO set is a later step).

## Brand rename exceptions

`web/src/codinghub/brand/rename.ts` exports `BRAND_RENAME_EXCEPTIONS` and `renameBrandText()`:
user-facing brand text is replaced with `CodingHub`, while these tokens stay verbatim:

- `https://ovis.sh/` — URL protocol and domain.
- `ovis.sh` — domain name.
- `ovis-server` — upstream CLI command name.
- `` `ovis` `` — upstream CLI command in a code span.
- `ovis.json` — upstream configuration file name.
- `~/.config/ovis/` — upstream configuration path.
- `.ovis/` — upstream configuration directory.
- `Copyright (c) 2026 devswha` — third-party acknowledgement retained verbatim in licence notices, not in UI text.
