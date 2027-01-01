import { ExternalLink as ExternalLinkIcon, Globe } from "lucide-react";

import { WEB_LINK_TARGETS } from "../lib/webPanel.ts";
import { useSettings } from "../lib/settings.ts";
import { useT } from "../lib/i18n.ts";
import { useMediaQuery } from "../lib/useMediaQuery.ts";
import { FILE_PANEL_DOCK_QUERY } from "../lib/filePanelWidth.ts";
import { canReuseExternalLinkTab } from "../lib/externalLink.ts";
import { Segmented, SettingsBare, SettingsGroup, SettingsRow, Toggle } from "./SettingsControls.tsx";

/**
 * Settings → Browser: where web addresses open and whether external links reuse one browser tab.
 */
export function BrowserPage(_props: { pcName?: string | null; appPc?: boolean } = {}) {
  const t = useT();
  const { settings, update } = useSettings();
  const filePanelAvailable = useMediaQuery(FILE_PANEL_DOCK_QUERY);
  return <SettingsBare.Provider value="rows">
    <SettingsGroup section="links">
      <SettingsRow icon={Globe} label={t("Web links")} description={t(filePanelAvailable ? "Where a web address opens when you click it; Shift-click opens it the other way. Only a page this PC serves, such as a dev server on localhost, can open beside the pane: any other site opens in a new tab." : "Where a web address opens when you press it; Shift-click opens it the other way. Only a page this PC serves, such as a dev server on localhost, can open in the app: any other site opens in a new tab.")} wide reset={["webLinks"]}>
        <Segmented label={t("Web links")} value={settings.webLinks} onChange={(webLinks) => update({ webLinks })} options={WEB_LINK_TARGETS.map((webLinks) => ({ value: webLinks, label: webLinks === "panel" ? t(filePanelAvailable ? "Beside the pane" : "In the app") : t("In a new tab") }))} />
      </SettingsRow>
      {canReuseExternalLinkTab() && <SettingsRow icon={ExternalLinkIcon} label={t("Reuse tab for external links")} description={t("Links that open outside this tab reuse one browser tab and do not open a new one each time.")} reset={["reuseExternalLinkTab"]}
        condition={<span className="settings-condition">{t("The site in that tab can see and navigate this tab.")}</span>}>
        <Toggle label={t("Reuse tab for external links")} checked={settings.reuseExternalLinkTab} onChange={(reuseExternalLinkTab) => update({ reuseExternalLinkTab })} />
      </SettingsRow>}
    </SettingsGroup>
  </SettingsBare.Provider>;
}
