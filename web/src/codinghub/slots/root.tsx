import "../brand/brand.css";

import type { ReactNode } from "react";
import { CodingHubStatusProvider } from "../status/context.tsx";

export function CodingHubRoot({ children }: { children: ReactNode }) {
  return <CodingHubStatusProvider>{children}</CodingHubStatusProvider>;
}
