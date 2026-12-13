import type { PaneView } from "../../lib/actions.ts";
import { QuickKeysBar } from "../keys/QuickKeysBar.tsx";
import { useCodingHubStatus } from "../status/context.tsx";

export function CodingHubPaneHead({
  paneId,
  view,
}: {
  paneId: string;
  view: PaneView;
  active: boolean;
}) {
  const { lockedTerms } = useCodingHubStatus();
  if (view !== "terminal") return null;
  return (
    <QuickKeysBar
      paneId={paneId}
      view={view}
      locked={lockedTerms.has(paneId)}
    />
  );
}
