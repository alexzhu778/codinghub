import { Lock, MousePointer2, Tags } from "lucide-react";

import { useSettings } from "../lib/settings.ts";
import { useT } from "../lib/i18n.ts";
import { SettingsBare, SettingsGroup, SettingsRow, Toggle } from "./SettingsControls.tsx";
import { AgentGroupNames } from "./AgentGroupNames.tsx";

export function ExperimentalPage() {
  const { settings, update } = useSettings();
  const t = useT();
  return (
    <SettingsBare.Provider value={true}>
    {/* each row names what the reader gets: the long sentences stay for search (G-098) */}
    <SettingsGroup section="experimental">
      <SettingsRow label={t("Named agent groups")} icon={Tags} description={t("Splits the Agents list into groups you name, such as Agents, Replies or Tasks, on every device. New workspace and New tab let you pick a group, and an agent's menu moves it to another.")} reset={["agentNamedGroups"]}>
        <Toggle label={t("Named agent groups")} checked={settings.agentNamedGroups} onChange={(agentNamedGroups) => update({ agentNamedGroups })} />
      </SettingsRow>
      {settings.agentNamedGroups && <AgentGroupNames />}
      <SettingsRow label={t("Lock pinned agents")} icon={Lock} description={t("Adds Lock agent to a pinned agent's menu. CodingHub then offers no way to close a locked agent's pane, tab or workspace, on any device; herdr itself or a script can still close it.")} reset={["agentLocks"]}>
        <Toggle label={t("Lock pinned agents")} checked={settings.agentLocks} onChange={(agentLocks) => update({ agentLocks })} />
      </SettingsRow>
      <SettingsRow label={t("Codex panes: let Codex select and scroll")} icon={MousePointer2} reset={["codexDrag"]} description={t("On this device, a drag in a Codex pane goes to Codex, which selects through its whole history and scrolls while the drag is held past the edge. Shift+drag (Option+drag on a Mac) still selects and copies in CodingHub.")}>
        <Toggle label={t("Codex panes: let Codex select and scroll")} checked={settings.codexDrag} onChange={(codexDrag) => update({ codexDrag })} />
      </SettingsRow>
    </SettingsGroup>
    </SettingsBare.Provider>
  );
}
