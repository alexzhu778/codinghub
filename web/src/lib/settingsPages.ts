import { useMemo } from "react";
import { Bell, Bot, Cpu, Gauge, GitBranch, Info, KeyRound, Keyboard, Layers, MessageSquare, Palette, Plug, Puzzle, Server, ShieldCheck, SquareTerminal, type LucideIcon } from "lucide-react";

import type { SettingsPageId } from "./paletteSettings.ts";
import { useTouchPhone } from "../components/SettingsControls.tsx";

export type SettingsPage = SettingsPageId;

/** The menu's groups, in order (T3 Code's settings sidebar): the first and the last go without a heading */
export type PageGroup = "general" | "agents" | "connections" | "more";

/* CODINGHUB-SEAM: CH-21 */
/* CODINGHUB-SEAM: CH-33 */
export const SETTINGS_PAGES: readonly { id: SettingsPage; icon: LucideIcon; group: PageGroup }[] = [
  { id: "appearance", icon: Palette, group: "general" },
  { id: "chat", icon: MessageSquare, group: "general" },
  { id: "terminal", icon: SquareTerminal, group: "general" },
  { id: "alerts", icon: Bell, group: "general" },
  { id: "shortcuts", icon: Keyboard, group: "general" },
  { id: "agents", icon: Bot, group: "agents" },
  { id: "permissions", icon: ShieldCheck, group: "agents" },
  { id: "models", icon: Cpu, group: "agents" },
  { id: "api-pool", icon: KeyRound, group: "agents" },
  { id: "github", icon: GitBranch, group: "agents" },
  { id: "plugins", icon: Puzzle, group: "agents" },
  { id: "mcp", icon: Plug, group: "agents" },
  { id: "usage", icon: Gauge, group: "agents" },
  { id: "runtime", icon: Layers, group: "connections" },
  { id: "environments", icon: Server, group: "connections" },
  { id: "about", icon: Info, group: "more" },
];

/** The pages this device lists: no Shortcuts on a phone. */
export function useSettingsPages(_agentCalls = false): readonly { id: SettingsPage; icon: LucideIcon; group: PageGroup }[] {
  const phone = useTouchPhone();
  return useMemo(() => SETTINGS_PAGES.filter(({ id }) => id !== "shortcuts" || !phone), [phone]);
}
