import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = resolve(HERE, "../../..");
const SOURCES_DIR = join(HERE, "sources");

const TILE_SOURCE = join(SOURCES_DIR, "codinghub-tile.svg");
const MARK_DARK_SOURCE = join(SOURCES_DIR, "codinghub-mark-on-dark.svg");
const MARK_LIGHT_SOURCE = join(SOURCES_DIR, "codinghub-mark-on-light.svg");

const BG_NAVY = "#0F172A";
const TEXT_ON_DARK = "#F8FAFC";
const TEXT_ON_LIGHT = "#0F172A";

interface RasterJob {
  readonly svg: string;
  readonly width: number;
  readonly height: number;
  readonly outputPath: string;
}

function extractSvgInner(svg: string): string {
  const match = svg.trim().match(/^<svg\b[^>]*>([\s\S]*?)<\/svg>$/i);
  if (!match || !match[1]) {
    throw new Error("Invalid source SVG: missing <svg>...</svg> wrapper");
  }
  return match[1].trim();
}

function namespaceIds(fragment: string, prefix: string): string {
  return fragment
    .replace(/\bid="([^"]+)"/g, `id="${prefix}-$1"`)
    .replace(/url\(#([^)]+)\)/g, `url(#${prefix}-$1)`);
}

function buildMaskableSvg(markOnDarkSvg: string): string {
  // Maskable icons fill the full 512x512 square with #0F172A and fit the glyph inside the central 80% safe zone.
  const inner = namespaceIds(extractSvgInner(markOnDarkSvg), "mask");
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512">`,
    `<rect width="512" height="512" fill="${BG_NAVY}"/>`,
    `<g transform="translate(51.2 51.2) scale(0.8)">${inner}</g>`,
    `</svg>`,
  ].join("");
}

function buildAppleTouchSvg(markOnDarkSvg: string): string {
  // iOS applies its own squircle mask; full-bleed #0F172A square avoids pale corner fringes.
  const inner = namespaceIds(extractSvgInner(markOnDarkSvg), "apple");
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512">`,
    `<rect width="512" height="512" fill="${BG_NAVY}"/>`,
    `<g transform="translate(25.6 25.6) scale(0.9)">${inner}</g>`,
    `</svg>`,
  ].join("");
}

function buildWordmarkSvg(markSvg: string, textColor: string, idPrefix: string): string {
  const inner = namespaceIds(extractSvgInner(markSvg), idPrefix);
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 204 72">`,
    `<g transform="translate(4 11) scale(0.09765625)">${inner}</g>`,
    `<text x="60" y="46" fill="${textColor}" font-family="Noto Sans, DejaVu Sans, Liberation Sans, sans-serif" font-size="25" font-weight="700" letter-spacing="-0.4">CodingHub</text>`,
    `</svg>`,
  ].join("");
}

function buildSocialPreviewSvg(tileSvg: string): string {
  const inner = namespaceIds(extractSvgInner(tileSvg), "og");
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1280 640">`,
    `<defs>`,
    `<radialGradient id="og-glow" cx="30%" cy="50%" r="65%">`,
    `<stop offset="0%" stop-color="#1E293B"/>`,
    `<stop offset="100%" stop-color="${BG_NAVY}"/>`,
    `</radialGradient>`,
    `<linearGradient id="og-bar" x1="0" y1="0" x2="1" y2="0">`,
    `<stop offset="0%" stop-color="#22D3EE"/>`,
    `<stop offset="100%" stop-color="#3B82F6"/>`,
    `</linearGradient>`,
    `</defs>`,
    `<rect width="1280" height="640" fill="url(#og-glow)"/>`,
    `<rect x="0" y="0" width="1280" height="8" fill="url(#og-bar)"/>`,
    `<g transform="translate(152 192) scale(0.5)">${inner}</g>`,
    `<text x="456" y="316" fill="${TEXT_ON_DARK}" font-family="Noto Sans, DejaVu Sans, Liberation Sans, sans-serif" font-size="92" font-weight="700" letter-spacing="-1.5">CodingHub</text>`,
    `<text x="460" y="384" fill="#94A3B8" font-family="Noto Sans, DejaVu Sans, Liberation Sans, sans-serif" font-size="34" font-weight="400">Multi-Agent Coding Workspace</text>`,
    `</svg>`,
  ].join("");
}

function rasterizeBatchWithRsvg(jobs: readonly RasterJob[]): void {
  const scratchDir = mkdtempSync(join(tmpdir(), "codinghub-brand-export-"));
  try {
    const manifest: Array<{ svgPath: string; width: number; height: number; outputPath: string }> = [];
    for (let i = 0; i < jobs.length; i += 1) {
      const job = jobs[i]!;
      const svgPath = join(scratchDir, `job-${i}.svg`);
      writeFileSync(svgPath, `${job.svg}\n`, "utf8");
      mkdirSync(dirname(job.outputPath), { recursive: true });
      manifest.push({
        svgPath,
        width: job.width,
        height: job.height,
        outputPath: job.outputPath,
      });
    }
    const manifestPath = join(scratchDir, "jobs.json");
    writeFileSync(manifestPath, JSON.stringify(manifest), "utf8");

    const pyCode = [
      "import json, sys, cairo, gi",
      "gi.require_version('Rsvg', '2.0')",
      "from gi.repository import Rsvg",
      "jobs = json.load(open(sys.argv[1], 'r', encoding='utf-8'))",
      "for job in jobs:",
      "    w = int(job['width'])",
      "    h = int(job['height'])",
      "    handle = Rsvg.Handle.new_from_file(job['svgPath'])",
      "    surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, w, h)",
      "    ctx = cairo.Context(surf)",
      "    vp = Rsvg.Rectangle()",
      "    vp.x, vp.y, vp.width, vp.height = 0.0, 0.0, float(w), float(h)",
      "    handle.render_document(ctx, vp)",
      "    surf.write_to_png(job['outputPath'])",
    ].join("\n");

    const res = spawnSync("python3", ["-c", pyCode, manifestPath], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    if (res.status !== 0) {
      throw new Error(`librsvg rasterization failed (exit ${res.status}): ${res.stderr || res.stdout}`);
    }
  } finally {
    rmSync(scratchDir, { recursive: true, force: true });
  }
}

function packPngFramesToIco(frames: readonly { width: number; height: number; png: Buffer }[]): Buffer {
  // Standard ICO container (ICONDIR 6 bytes + ICONDIRENTRY 16 bytes each + embedded PNG payloads).
  const count = frames.length;
  const headerSize = 6 + count * 16;
  const header = Buffer.alloc(headerSize);
  header.writeUInt16LE(0, 0);
  header.writeUInt16LE(1, 2);
  header.writeUInt16LE(count, 4);

  let offset = headerSize;
  const chunks: Buffer[] = [header];
  for (let i = 0; i < count; i += 1) {
    const frame = frames[i]!;
    const entryOffset = 6 + i * 16;
    header.writeUInt8(frame.width >= 256 ? 0 : frame.width, entryOffset);
    header.writeUInt8(frame.height >= 256 ? 0 : frame.height, entryOffset + 1);
    header.writeUInt8(0, entryOffset + 2);
    header.writeUInt8(0, entryOffset + 3);
    header.writeUInt16LE(1, entryOffset + 4);
    header.writeUInt16LE(32, entryOffset + 6);
    header.writeUInt32LE(frame.png.length, entryOffset + 8);
    header.writeUInt32LE(offset, entryOffset + 12);
    offset += frame.png.length;
    chunks.push(frame.png);
  }
  return Buffer.concat(chunks);
}

export function readPngDimensions(filePath: string): { width: number; height: number } {
  const buf = readFileSync(filePath);
  const sig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (buf.length < 24 || !buf.subarray(0, 8).equals(sig)) {
    throw new Error(`Not a valid PNG file: ${filePath}`);
  }
  return {
    width: buf.readUInt32BE(16),
    height: buf.readUInt32BE(20),
  };
}

export function readIcoDimensions(filePath: string): Array<{ width: number; height: number }> {
  const buf = readFileSync(filePath);
  if (buf.length < 6 || buf.readUInt16LE(0) !== 0 || buf.readUInt16LE(2) !== 1) {
    throw new Error(`Not a valid ICO file: ${filePath}`);
  }
  const count = buf.readUInt16LE(4);
  const out: Array<{ width: number; height: number }> = [];
  for (let i = 0; i < count; i += 1) {
    const off = 6 + i * 16;
    const rawW = buf.readUInt8(off);
    const rawH = buf.readUInt8(off + 1);
    out.push({ width: rawW === 0 ? 256 : rawW, height: rawH === 0 ? 256 : rawH });
  }
  return out;
}

export function exportBrandAssets(): void {
  const tileSvg = readFileSync(TILE_SOURCE, "utf8").trim();
  const markDarkSvg = readFileSync(MARK_DARK_SOURCE, "utf8").trim();
  const markLightSvg = readFileSync(MARK_LIGHT_SOURCE, "utf8").trim();

  const logoDarkSvg = buildWordmarkSvg(markDarkSvg, TEXT_ON_DARK, "ld");
  const logoLightSvg = buildWordmarkSvg(markLightSvg, TEXT_ON_LIGHT, "ll");
  const maskableSvg = buildMaskableSvg(markDarkSvg);
  const appleTouchSvg = buildAppleTouchSvg(markDarkSvg);
  const socialPreviewSvg = buildSocialPreviewSvg(tileSvg);

  // 1. Write vector SVGs directly derived from the 3 canonical Option B sources.
  writeFileSync(join(HERE, "mark.svg"), `${tileSvg}\n`, "utf8");
  writeFileSync(join(HERE, "logo-dark.svg"), `${logoDarkSvg}\n`, "utf8");
  writeFileSync(join(HERE, "logo-light.svg"), `${logoLightSvg}\n`, "utf8");
  writeFileSync(join(WEB_ROOT, "public", "favicon.svg"), `${tileSvg}\n`, "utf8");

  // 2. Rasterize all PNG targets + temporary 16x16 / 32x32 frames for favicon.ico.
  const icoTempDir = mkdtempSync(join(tmpdir(), "codinghub-ico-"));
  const ico16Path = join(icoTempDir, "favicon-16.png");
  const ico32Path = join(icoTempDir, "favicon-32.png");
  try {
    const jobs: RasterJob[] = [
      { svg: tileSvg, width: 16, height: 16, outputPath: ico16Path },
      { svg: tileSvg, width: 32, height: 32, outputPath: ico32Path },
      { svg: tileSvg, width: 64, height: 64, outputPath: join(WEB_ROOT, "public", "favicon.png") },
      { svg: appleTouchSvg, width: 180, height: 180, outputPath: join(WEB_ROOT, "public", "apple-touch-icon.png") },
      { svg: socialPreviewSvg, width: 1280, height: 640, outputPath: join(WEB_ROOT, "public", "social-preview.png") },
      { svg: tileSvg, width: 96, height: 96, outputPath: join(WEB_ROOT, "public", "icons", "badge-96.png") },
      { svg: tileSvg, width: 192, height: 192, outputPath: join(WEB_ROOT, "public", "icons", "icon-192.png") },
      { svg: tileSvg, width: 512, height: 512, outputPath: join(WEB_ROOT, "public", "icons", "icon-512.png") },
      { svg: maskableSvg, width: 192, height: 192, outputPath: join(WEB_ROOT, "public", "icons", "icon-maskable-192.png") },
      { svg: maskableSvg, width: 512, height: 512, outputPath: join(WEB_ROOT, "public", "icons", "icon-maskable-512.png") },
      { svg: logoDarkSvg, width: 408, height: 144, outputPath: join(WEB_ROOT, "src", "assets", "brand", "logo-dark.png") },
      { svg: logoLightSvg, width: 408, height: 144, outputPath: join(WEB_ROOT, "src", "assets", "brand", "logo-light.png") },
    ];
    rasterizeBatchWithRsvg(jobs);

    const icoBuf = packPngFramesToIco([
      { width: 16, height: 16, png: readFileSync(ico16Path) },
      { width: 32, height: 32, png: readFileSync(ico32Path) },
    ]);
    writeFileSync(join(WEB_ROOT, "public", "favicon.ico"), icoBuf);
  } finally {
    rmSync(icoTempDir, { recursive: true, force: true });
  }
}

export function verifyDistBrandAssets(rootDir = join(WEB_ROOT, "dist")): void {
  const manifestPath = join(rootDir, "manifest.webmanifest");
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8")) as {
    icons: Array<{ src: string; sizes: string; purpose?: string }>;
  };

  for (const icon of manifest.icons) {
    const rel = icon.src.split("?")[0]!.replace(/^\/+/, "");
    const abs = join(rootDir, rel);
    const dims = readPngDimensions(abs);
    const actual = `${dims.width}x${dims.height}`;
    if (actual !== icon.sizes) {
      throw new Error(`Manifest mismatch for ${rel}: expected ${icon.sizes}, got ${actual}`);
    }
    console.log(`OK manifest icon ${rel} (${icon.purpose ?? "any"}): ${actual}`);
  }

  const fixedPngChecks: Array<[string, number, number]> = [
    [join(rootDir, "favicon.png"), 64, 64],
    [join(rootDir, "apple-touch-icon.png"), 180, 180],
    [join(rootDir, "social-preview.png"), 1280, 640],
    [join(rootDir, "icons", "badge-96.png"), 96, 96],
    [join(WEB_ROOT, "src", "assets", "brand", "logo-dark.png"), 408, 144],
    [join(WEB_ROOT, "src", "assets", "brand", "logo-light.png"), 408, 144],
  ];
  for (const [filePath, expW, expH] of fixedPngChecks) {
    const dims = readPngDimensions(filePath);
    if (dims.width !== expW || dims.height !== expH) {
      throw new Error(`Dimension mismatch for ${filePath}: expected ${expW}x${expH}, got ${dims.width}x${dims.height}`);
    }
    console.log(`OK png ${filePath.slice(WEB_ROOT.length + 1)}: ${dims.width}x${dims.height}`);
  }

  const icoDims = readIcoDimensions(join(rootDir, "favicon.ico"));
  const icoSummary = icoDims.map((d) => `${d.width}x${d.height}`).join(",");
  if (icoSummary !== "16x16,32x32") {
    throw new Error(`Unexpected favicon.ico sizes: ${icoSummary}`);
  }
  console.log(`OK ico dist/favicon.ico: ${icoSummary}`);
  console.log("BRAND_ASSETS_VERIFIED_OK");
}

if (import.meta.main) {
  const args = new Set(process.argv.slice(2));
  if (args.has("--verify-dist")) {
    verifyDistBrandAssets();
  } else {
    exportBrandAssets();
    console.log("BRAND_ASSETS_EXPORTED_OK");
    if (args.has("--verify")) {
      verifyDistBrandAssets();
    }
  }
}
