const STYLE_ID = "ch-status-styles";

const CSS_TEXT = [
  '.pane-frame[data-ch-pty-locked="1"] { cursor: not-allowed; }',
  ".ch-pty-lock-overlay { position: absolute; inset: 0; z-index: 9999; display: flex; align-items: center; justify-content: center; background: transparent; cursor: not-allowed; }",
  ".ch-pty-lock-overlay .ch-pty-card { display: flex; flex-direction: column; align-items: center; gap: 8px; max-width: min(392px, 86%); padding: 18px 21px; border-radius: 12px; text-align: center; background: rgba(16, 24, 40, 0.92); border: 2px solid #3fa0ff; color: #eaf3ff; box-shadow: 0 14px 40px rgba(0, 0, 0, 0.55); }",
  ".ch-pty-lock-overlay .ch-pty-icon { font-size: 36px; line-height: 1.2; }",
  ".ch-pty-lock-overlay .ch-pty-main { font-size: 14px; font-weight: 700; }",
  ".ch-pty-lock-overlay .ch-pty-sub { font-size: 11px; color: #a8b6cd; max-width: 100%; }",
  ".ch-pty-lock-overlay .ch-pty-hint { font-size: 11px; color: #8ec2ff; background: rgba(28, 45, 74, 0.6); border: 1px solid #2c4a77; border-radius: 8px; padding: 4px 10px; }",
  ".ch-pty-lock-overlay .ch-pty-meta { font-size: 10px; color: #8c95a6; }",
  ".ch-mail-preview { position: absolute; top: 8px; right: 10px; z-index: 9998; padding: 3px 10px; border-radius: 999px; font-size: 12px; font-weight: 600; color: #ffd88a; background: rgba(60, 42, 12, 0.85); border: 1px solid #8a6d2f; pointer-events: none; }",
  ".ch-mail-banner { position: absolute; left: 50%; bottom: 12%; transform: translateX(-50%); z-index: 9998; display: flex; align-items: center; gap: 10px; max-width: 86%; padding: 8px 12px; border-radius: 10px; background: rgba(16, 24, 40, 0.92); border: 1px solid #3fa0ff; color: #eaf3ff; font-size: 13px; pointer-events: none; }",
  ".ch-mail-banner .ch-mail-send-btn { pointer-events: auto; padding: 4px 14px; border-radius: 8px; border: 1px solid #3fa0ff; background: rgba(28, 45, 74, 0.85); color: #8ec2ff; font-size: 13px; font-weight: 600; cursor: pointer; white-space: nowrap; }",
  ".ch-mail-banner .ch-mail-send-btn[disabled] { opacity: 0.55; cursor: wait; }",
  ".ch-mail-banner .ch-mail-discard-btn { pointer-events: auto; padding: 4px 12px; border-radius: 8px; border: 1px solid #b4544a; background: rgba(74, 28, 24, 0.85); color: #ffb4a8; font-size: 13px; font-weight: 600; cursor: pointer; white-space: nowrap; }",
  ".ch-mail-banner .ch-mail-discard-btn[disabled] { opacity: 0.55; cursor: wait; }",
  ".ch-mail-cards { position: absolute; right: 10px; bottom: 10px; z-index: 9998; display: flex; flex-direction: column; gap: 8px; max-width: min(360px, 62%); pointer-events: none; }",
  ".ch-mail-card { display: flex; flex-direction: column; gap: 6px; padding: 10px 12px; border-radius: 10px; background: rgba(16, 24, 40, 0.94); border: 1px solid #d08b3f; color: #ffe9c7; font-size: 12px; pointer-events: auto; }",
  ".ch-mail-card-title { font-weight: 700; }",
  ".ch-mail-card-text { max-height: 120px; overflow: auto; white-space: pre-wrap; word-break: break-word; color: #dce1ea; user-select: text; }",
  ".ch-mail-card .ch-mail-copy-btn { align-self: flex-start; padding: 3px 12px; border-radius: 7px; border: 1px solid #d08b3f; background: rgba(90, 60, 20, 0.55); color: #ffe9c7; font-size: 12px; cursor: pointer; }",
  ".ch-mail-stuck-cards { position: absolute; left: 10px; bottom: 10px; z-index: 9998; display: flex; flex-direction: column; gap: 8px; max-width: min(420px, 62%); pointer-events: none; }",
  ".ch-mail-stuck-card { display: flex; flex-direction: column; gap: 6px; padding: 10px 12px; border-radius: 10px; background: rgba(40, 16, 16, 0.94); border: 1px solid #b4544a; color: #ffd6cf; font-size: 12px; pointer-events: auto; }",
  ".ch-mail-stuck-card .ch-mail-stuck-id { font-family: monospace; word-break: break-all; color: #f2c4bb; }",
  ".ch-mail-stuck-card .ch-mail-discard-btn { align-self: flex-start; padding: 3px 12px; border-radius: 7px; border: 1px solid #b4544a; background: rgba(74, 28, 24, 0.65); color: #ffb4a8; font-size: 12px; cursor: pointer; }",
  ".ch-rotate-stage-overlay { position: absolute; top: 12px; left: 50%; transform: translateX(-50%); z-index: 9997; display: flex; flex-wrap: wrap; align-items: center; gap: 10px; max-width: min(520px, 90%); padding: 10px 16px; border-radius: 12px; background: rgba(16, 24, 40, 0.94); border: 1.5px solid #3fa0ff; color: #eaf3ff; box-shadow: 0 10px 28px rgba(0, 0, 0, 0.45); pointer-events: none; }",
  ".ch-rotate-stage-overlay.rotating_blocked { border-color: #f59e0b; background: rgba(46, 26, 12, 0.94); color: #fef3c7; }",
  ".ch-rotate-stage-overlay .rot-stage-icon { font-size: 20px; line-height: 1; }",
  ".ch-rotate-stage-overlay .rot-stage-main { font-size: 13px; font-weight: 700; }",
  ".ch-rotate-stage-overlay .rot-stage-sub { font-size: 11px; opacity: 0.85; }",
  ".ch-rotate-stage-overlay .rot-stage-err { font-size: 11px; color: #fecaca; margin-top: 4px; }",
  ".ch-rotate-stage-overlay .ch-rotate-cancel-btn { pointer-events: auto; flex-shrink: 0; margin-left: auto; padding: 5px 12px; border-radius: 8px; border: 1px solid #f59e0b; background: #92400e; color: #fffbeb; font-size: 12px; font-weight: 600; line-height: 1.2; cursor: pointer; white-space: nowrap; }",
  ".ch-rotate-stage-overlay .ch-rotate-cancel-btn:hover:not([disabled]) { background: #b45309; border-color: #fbbf24; }",
  ".ch-rotate-stage-overlay .ch-rotate-cancel-btn[disabled] { opacity: 0.6; cursor: wait; }",
  ".ch-quick-keys { position: relative; display: inline-flex; align-items: center; gap: 2px; margin-left: 4px; }",
  ".ch-quick-keys--floating { position: absolute; top: 8px; right: 10px; z-index: 9996; background: rgba(16, 24, 40, 0.82); border: 1px solid rgba(148, 163, 184, 0.25); border-radius: 8px; padding: 2px 4px; backdrop-filter: blur(6px); }",
  ".ch-quick-keys-btn { display: inline-flex; align-items: center; gap: 3px; height: 24px; padding: 0 7px; border-radius: 6px; border: 1px solid rgba(148, 163, 184, 0.3); background: rgba(30, 41, 59, 0.72); color: #e2e8f0; font-size: 11px; font-weight: 600; cursor: pointer; white-space: nowrap; user-select: none; box-sizing: border-box; }",
  '.ch-quick-keys-btn:hover:not([aria-disabled="true"]) { background: rgba(51, 65, 85, 0.9); border-color: rgba(148, 163, 184, 0.5); }',
  '.ch-quick-keys-btn[aria-disabled="true"] { opacity: 0.45; cursor: not-allowed; }',
  ".ch-quick-keys-menu { position: absolute; top: calc(100% + 4px); right: 0; z-index: 10000; min-width: 116px; padding: 4px; border-radius: 8px; background: rgba(15, 23, 42, 0.96); border: 1px solid rgba(148, 163, 184, 0.3); box-shadow: 0 10px 26px rgba(0, 0, 0, 0.45); display: flex; flex-direction: column; gap: 2px; }",
  ".ch-quick-keys-item { display: block; text-align: left; padding: 5px 8px; border-radius: 6px; border: none; background: transparent; color: #e2e8f0; font-size: 11px; font-family: monospace; cursor: pointer; user-select: none; }",
  ".ch-quick-keys-item:hover { background: rgba(59, 130, 246, 0.25); }",
  ".ch-quick-keys-toast { position: absolute; top: calc(100% + 6px); right: 0; z-index: 10001; padding: 4px 10px; border-radius: 7px; font-size: 11px; white-space: nowrap; pointer-events: none; background: rgba(15, 23, 42, 0.95); border: 1px solid rgba(56, 189, 248, 0.45); color: #e0f2fe; box-shadow: 0 6px 18px rgba(0, 0, 0, 0.4); }",
  ".ch-quick-keys-toast.is-err { border-color: rgba(248, 113, 113, 0.6); color: #fecaca; }",
  ".ch-sidebar-status { display: flex; flex-direction: column; gap: 6px; padding: 6px 8px; }",
  ".ch-sidebar-rotate-badge { display: inline-flex; align-items: center; gap: 6px; width: 100%; padding: 6px 10px; border-radius: 8px; border: 1px solid rgba(63, 160, 255, 0.45); background: rgba(28, 45, 74, 0.72); color: #dbeafe; font-size: 12px; font-weight: 600; cursor: pointer; text-align: left; }",
  ".ch-sidebar-rotate-badge.rotating_blocked { border-color: rgba(245, 158, 11, 0.6); background: rgba(66, 36, 12, 0.8); color: #fef3c7; }",
  ".ch-alerts-banner { position: fixed; top: 8px; left: 50%; transform: translateX(-50%); z-index: 10002; display: flex; flex-direction: column; gap: 6px; max-width: min(640px, 92vw); pointer-events: none; }",
  ".ch-alert-row { display: flex; align-items: center; justify-content: space-between; gap: 10px; padding: 8px 12px; border-radius: 10px; background: rgba(60, 20, 20, 0.95); border: 1px solid #ef4444; color: #fee2e2; font-size: 12px; box-shadow: 0 8px 24px rgba(0, 0, 0, 0.45); pointer-events: auto; }",
  ".ch-alert-close { border: none; background: transparent; color: #fca5a5; cursor: pointer; font-size: 14px; line-height: 1; padding: 2px 4px; }",
].join("\n");

export function ensureCodingHubStatusStyles(): void {
  if (typeof document === "undefined") return;
  if (document.getElementById(STYLE_ID)) return;
  const style = document.createElement("style");
  style.id = STYLE_ID;
  style.textContent = CSS_TEXT;
  (document.head || document.documentElement).appendChild(style);
}
