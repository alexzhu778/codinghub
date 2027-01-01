import type { ComponentProps } from "react";

import { useT } from "../lib/i18n.ts";
import { RuntimeFacts } from "./SettingsAboutPage.tsx";
import { SettingsBare } from "./SettingsControls.tsx";

/**
 * Settings → Runtime: read-only status for codinghub-core (/_portal/api/runtime-status) and herdr-core (/api/health).
 */
export function ThisPcRuntime(facts: ComponentProps<typeof RuntimeFacts>) {
  const t = useT();
  return <SettingsBare.Provider value="rows"><RuntimeFacts {...facts} title={t("This PC")} /></SettingsBare.Provider>;
}
