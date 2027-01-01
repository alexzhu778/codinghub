import { describe, expect, it } from "bun:test";
import { isSafeInlineSvg } from "./svgGuard.ts";

describe("isSafeInlineSvg (I-656 #2)", () => {
  it("accepts clean inline SVG markup", () => {
    expect(isSafeInlineSvg('<svg viewBox="0 0 16 16"><path d="M1 1h14v14H1z"/></svg>')).toBe(true);
    expect(isSafeInlineSvg('  <SVG width="12" height="12"><circle cx="6" cy="6" r="5"/></SVG>  ')).toBe(true);
  });

  it("rejects empty string and non-SVG HTML", () => {
    expect(isSafeInlineSvg("")).toBe(false);
    expect(isSafeInlineSvg("   ")).toBe(false);
    expect(isSafeInlineSvg("<div><svg></svg></div>")).toBe(false);
    expect(isSafeInlineSvg("<img src=x />")).toBe(false);
    expect(isSafeInlineSvg("<svg><rect/></svg><div>tail</div>")).toBe(false);
  });

  it("rejects dangerous tags, event handlers, and javascript: URIs", () => {
    expect(isSafeInlineSvg('<svg><script>alert(1)</script></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><SCRIPT>alert(1)</SCRIPT></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><foreignObject><div>hi</div></foreignObject></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><foreignobject></foreignobject></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg onload="alert(1)"><circle/></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><rect onclick = "evil()"/></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><a href="javascript:alert(1)"><path/></a></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><a href="JaVaScRiPt:alert(1)"><path/></a></svg>')).toBe(false);
  });

  it("strips leading xml declaration and comments before validating (I-667 #3)", () => {
    expect(isSafeInlineSvg('<?xml version="1.0" encoding="UTF-8"?><svg viewBox="0 0 16 16"><path d="M0 0h16v16H0z"/></svg>')).toBe(true);
    expect(isSafeInlineSvg('<!-- icon -->\n<?xml version="1.0"?>\n<!-- v2 -->\n<svg viewBox="0 0 16 16"><circle cx="8" cy="8" r="6"/></svg>')).toBe(true);
    expect(isSafeInlineSvg('<!-- bad --><div><svg/></div>')).toBe(false);
  });

  it("rejects numeric entities, embedded elements, and data:text/html (I-667 #3)", () => {
    expect(isSafeInlineSvg('<svg><a href="&#106;avascript:alert(1)"><path/></a></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><a href="&#x6a;avascript:alert(1)"><path/></a></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><iframe src="https://evil.example"></iframe></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><object data="evil.swf"></object></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><embed src="evil.swf"/></svg>')).toBe(false);
    expect(isSafeInlineSvg('<svg><a href="data:text/html,<script>alert(1)</script>"><path/></a></svg>')).toBe(false);
  });

  it("accepts all existing repository builtin/brand/badge SVG icons and inline plugin icon sample", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const webRoot = path.resolve(import.meta.dir, "../../..");
    const files = [
      "public/favicon.svg",
      "public/store-badges/app-store-en.svg",
      "src/codinghub/brand/logo-dark.svg",
      "src/codinghub/brand/logo-light.svg",
      "src/codinghub/brand/mark.svg",
      "src/codinghub/brand/sources/codinghub-mark-on-dark.svg",
      "src/codinghub/brand/sources/codinghub-mark-on-light.svg",
      "src/codinghub/brand/sources/codinghub-tile.svg",
    ];
    for (const rel of files) {
      const content = fs.readFileSync(path.join(webRoot, rel), "utf8");
      expect(isSafeInlineSvg(content), `expected safe SVG: ${rel}`).toBe(true);
    }
    const inlinePluginSample = '<svg viewBox="0 0 16 16"><defs><linearGradient id="g1"><stop offset="0" stop-color="#fff"/></linearGradient></defs><rect width="16" height="16" fill="url(#g1)"/><use href="#g1"/></svg>';
    expect(isSafeInlineSvg(inlinePluginSample)).toBe(true);
  });
});
