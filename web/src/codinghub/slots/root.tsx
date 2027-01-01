import "../brand/brand.css";

import type { ReactNode } from "react";
import { TestModeBanner } from "../auth/TestModeBanner.tsx";
import { CodingHubStatusProvider } from "../status/context.tsx";

export function CodingHubRoot({ children }: { children: ReactNode }) {
  return (
    <CodingHubStatusProvider>
      <TestModeBanner />
      {children}
    </CodingHubStatusProvider>
  );
}
