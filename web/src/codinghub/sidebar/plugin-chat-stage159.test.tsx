import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

describe("Stage 159 S1b: plugin seat row alignment and always-visible tail actions", () => {
  test("1. sidebar.css aligns .ch-sb-plugin-seat-row padding/gap and keeps status dot and menu button side-by-side", () => {
    const css = readFileSync(new URL("./sidebar.css", import.meta.url), "utf8");

    const rowMatch = css.match(/\.ch-sb-plugin-seat-row\s*\{([^}]*)\}/);
    expect(rowMatch).not.toBeNull();
    const rowBlock = rowMatch![1];
    expect(rowBlock).toContain("gap: 6px;");
    expect(rowBlock).toContain("padding: 4px 8px 4px calc(8px + 2ch);");

    const tailHoverMatch = css.match(/\.ch-sb-plugin-seat-tail-hover\s*\{([^}]*)\}/);
    expect(tailHoverMatch).not.toBeNull();
    const tailHoverBlock = tailHoverMatch![1];
    expect(tailHoverBlock).toContain("display: inline-flex;");
    expect(tailHoverBlock).toContain("align-items: center;");
    expect(tailHoverBlock).not.toContain("display: none");

    // No hover/focus/menu-open display:none swap hiding the status indicator
    expect(css).not.toMatch(/\.ch-sb-plugin-seat-row:hover\s+\.ch-sb-plugin-seat-tail-default/);
    expect(css).not.toMatch(/\.ch-sb-plugin-seat-row:focus-within\s+\.ch-sb-plugin-seat-tail-default/);
    expect(css).not.toMatch(/\.ch-sb-plugin-seat-row\.is-menu-open\s+\.ch-sb-plugin-seat-tail-default/);
  });
});
