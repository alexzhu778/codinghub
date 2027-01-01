import { existsSync, readFileSync } from "node:fs";
import { Glob } from "bun";

const SKIPS_FILE = "codinghub-test-skips.json";
const SKIPS_LABEL = "web/codinghub-test-skips.json";
const CONCURRENCY = 4;

const escapeRegex = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

const entries = JSON.parse(readFileSync(SKIPS_FILE, "utf8"));
if (!Array.isArray(entries)) {
  console.error(`Invalid ${SKIPS_LABEL}: expected an array`);
  process.exit(1);
}

const missing = [];
const duplicates = [];
const seen = new Set();
const wholeSkips = new Set();
const partialSkips = new Map();
let partialSkipCount = 0;

for (const entry of entries) {
  const file = entry?.file;
  if (typeof file !== "string" || !file) {
    console.error(`Invalid ${SKIPS_LABEL}: entry missing file`);
    process.exit(1);
  }
  if (seen.has(file)) duplicates.push(file);
  seen.add(file);
  if (!existsSync(file)) missing.push(file);
  if (Array.isArray(entry.tests) && entry.tests.length > 0) {
    partialSkips.set(file, entry.tests);
    partialSkipCount += entry.tests.length;
  } else {
    wholeSkips.add(file);
  }
}

if (missing.length || duplicates.length) {
  for (const f of missing) console.error(`ERROR: skip entry not found on disk: ${f}`);
  for (const f of duplicates) console.error(`ERROR: duplicate skip entry: ${f}`);
  console.error(`Skip manifest validation failed (${SKIPS_LABEL})`);
  process.exit(1);
}

const allFiles = [...new Glob("**/*.{test,spec}.{ts,tsx}").scanSync(".")]
  .map((f) => f.replaceAll("\\", "/"))
  .filter((f) => !f.includes("node_modules/"))
  .sort();

const filters = process.argv.slice(2);
const selected = filters.length
  ? allFiles.filter((f) => filters.some((x) => f.includes(x)))
  : allFiles;
const toRun = selected.filter((f) => !wholeSkips.has(f));
const wholeSkippedInRun = selected.length - toRun.length;

let passedFiles = 0;
let failedFiles = 0;
let passedTests = 0;
let failedTests = 0;
let filteredOutTests = 0;

const parseCount = (text, label) => {
  const m = text.match(new RegExp(`^\\s*(\\d+)\\s+${label}\\b`, "m"));
  return m ? Number(m[1]) : 0;
};

const queue = [...toRun];
await Promise.all(
  Array.from({ length: Math.min(CONCURRENCY, queue.length || 1) }, async () => {
    for (let file; (file = queue.shift()); ) {
      const args = [process.execPath, "test", file];
      const skipTests = partialSkips.get(file);
      if (skipTests?.length) {
        const pattern = `^(?!.*(?:${skipTests.map(escapeRegex).join("|")})).*$`;
        args.push("--test-name-pattern", pattern);
      }
      const proc = Bun.spawn(args, { stdout: "pipe", stderr: "pipe" });
      const [rc, out, err] = await Promise.all([
        proc.exited,
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
      ]);
      const combined = `${out}${err}`;
      passedTests += parseCount(combined, "pass");
      const fileFails = parseCount(combined, "fail");
      failedTests += fileFails;
      filteredOutTests += parseCount(combined, "filtered out");
      if (rc !== 0 || fileFails > 0) {
        failedFiles++;
        console.error(`FAIL ${file} (rc=${rc})\n${combined}`);
      } else {
        passedFiles++;
      }
    }
  }),
);

console.log(
  `run-tests: ${passedTests} passed, ${failedTests} failed (${passedFiles}/${toRun.length} files passed, ${failedFiles} files failed), ` +
    `${wholeSkippedInRun} whole-file skipped, ${partialSkipCount} partial-skip tests configured (${filteredOutTests} filtered out), ` +
    `skip list: ${SKIPS_LABEL}`,
);

process.exit(failedFiles > 0 || failedTests > 0 ? 1 : 0);
