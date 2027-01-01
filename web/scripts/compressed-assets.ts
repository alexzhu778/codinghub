import { readdir, readFile, unlink, writeFile } from "node:fs/promises";
import { join, relative } from "node:path";
import { promisify } from "node:util";
import { brotliCompress, constants, gzip } from "node:zlib";
import type { Plugin } from "vite";

const brotli = promisify(brotliCompress), gz = promisify(gzip);
export const MIN_COMPRESS_BYTES = 1024;
export const COMPRESS_EXT_RE = /\.(?:js|css|wasm|html|svg|json|webmanifest)$/i;

async function walkFiles(dir: string): Promise<string[]> {
  const entries = await readdir(dir, { withFileTypes: true });
  const out: string[] = [];
  for (const ent of entries) {
    const full = join(dir, ent.name);
    if (ent.isDirectory()) out.push(...(await walkFiles(full)));
    else if (ent.isFile()) out.push(full);
  }
  return out;
}

export async function compressDistDir(dir: string, pages: string[] = []): Promise<void> {
  const allFiles = await walkFiles(dir);
  const existingSidecars = new Set(allFiles.filter(f => /\.(?:br|gz)$/i.test(f)));
  const keptSidecars = new Set<string>();
  const startup = (relPosix: string): boolean => pages.some(html => html.includes(relPosix));

  await Promise.all(allFiles.filter(f => !/\.(?:br|gz)$/i.test(f)).map(async fullPath => {
    const relPosix = relative(dir, fullPath).split("\\").join("/");
    if (relPosix === "sw.js" || !COMPRESS_EXT_RE.test(relPosix)) return;
    const bytes = await readFile(fullPath);
    if (bytes.length <= MIN_COMPRESS_BYTES) return;
    const quality = startup(relPosix) ? 11 : 5;
    const [br, gzBuf] = await Promise.all([
      brotli(bytes, { params: { [constants.BROTLI_PARAM_QUALITY]: quality } }),
      gz(bytes, { level: 9 }),
    ]);
    if (br.length < bytes.length) {
      const brPath = `${fullPath}.br`;
      await writeFile(brPath, br);
      keptSidecars.add(brPath);
    }
    if (gzBuf.length < bytes.length) {
      const gzPath = `${fullPath}.gz`;
      await writeFile(gzPath, gzBuf);
      keptSidecars.add(gzPath);
    }
  }));

  await Promise.all([...existingSidecars].filter(f => !keptSidecars.has(f)).map(f => unlink(f).catch(() => {})));
}

export function compressedAssets(): Plugin {
  let outDir: string | null = null;
  let pages: string[] = [];
  return {
    name: "compressed-static-assets",
    writeBundle(options, bundle) {
      outDir = options.dir ?? null;
      pages = Object.values(bundle).flatMap(asset =>
        asset.type === "asset" && asset.fileName.endsWith(".html") ? [String(asset.source)] : []);
    },
    async closeBundle() {
      if (!outDir) return;
      await compressDistDir(outDir, pages);
    },
  };
}
