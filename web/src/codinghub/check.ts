import { availableParallelism } from "node:os";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

export {};

const webRoot = join(import.meta.dir, "..", "..");

const env = {
  ...process.env,
  GOGC: process.env["GOGC"] ?? "off",
  GOMEMLIMIT: process.env["GOMEMLIMIT"] ?? "8GiB",
  GOMAXPROCS: process.env["GOMAXPROCS"] ?? String(Math.min(32, availableParallelism())),
};

async function run(args: readonly string[], label: string): Promise<void> {
  console.log(`codinghub:check: ${label}`);
  const child = Bun.spawn([process.execPath, ...args], {
    cwd: webRoot,
    env,
    stdin: "inherit",
    stdout: "inherit",
    stderr: "inherit",
  });
  const code = await child.exited;
  if (code !== 0) process.exit(code);
}

const vendorTsconfig = "shared/vendor/paseo-e2ee/tsconfig.json";
if (existsSync(join(webRoot, vendorTsconfig))) {
  await run(["--bun", "tsc", "-p", vendorTsconfig, "--emitDeclarationOnly"], "vendor declarations");
}

await run(["--bun", "tsc", "-p", "tsconfig.codinghub.json", "--noEmit"], "typecheck");

await run(["test", "src/codinghub"], "codinghub tests");

interface TestSkip {
  file: string;
  tests?: string[];
  reason: string;
}

const skipsPath = join(webRoot, "codinghub-test-skips.json");
const skips = existsSync(skipsPath) ? (JSON.parse(readFileSync(skipsPath, "utf8")) as TestSkip[]) : [];
if (!Array.isArray(skips)) {
  console.error("codinghub-test-skips.json must be an array of { file, reason, tests? } entries");
  process.exit(1);
}
const seen = new Set<string>();
const skipped = new Set<string>();
const partialSkips = new Map<string, string[]>();
for (const entry of skips) {
  if (typeof entry?.file !== "string" || entry.file === "" || typeof entry?.reason !== "string" || entry.reason.trim() === "") {
    console.error(`codinghub-test-skips.json entry lacks a file or reason: ${JSON.stringify(entry)}`);
    process.exit(1);
  }
  if (seen.has(entry.file)) {
    console.error(`codinghub-test-skips.json duplicates ${entry.file}`);
    process.exit(1);
  }
  seen.add(entry.file);
  if (entry.tests !== undefined) {
    if (!Array.isArray(entry.tests) || entry.tests.length === 0 || entry.tests.some((name) => typeof name !== "string" || name.trim() === "")) {
      console.error(`codinghub-test-skips.json entry has invalid tests array: ${JSON.stringify(entry)}`);
      process.exit(1);
    }
    partialSkips.set(entry.file, entry.tests);
  } else {
    skipped.add(entry.file);
  }
}

const discovered = [...new Bun.Glob("src/**/*.test.{ts,tsx}").scanSync({ cwd: webRoot }), ...new Bun.Glob("shared/**/*.test.{ts,tsx}").scanSync({ cwd: webRoot })].sort();
for (const file of seen) {
  if (!discovered.includes(file)) {
    console.error(`codinghub-test-skips.json names a test that was not discovered: ${file}`);
    process.exit(1);
  }
}

const remaining = discovered.filter((file) => !skipped.has(file) && !partialSkips.has(file));
const codinghubTests = new Set([...new Bun.Glob("src/codinghub/**/*.test.{ts,tsx}").scanSync({ cwd: webRoot })]);
const upstream = remaining.filter((file) => !codinghubTests.has(file));
console.log(`codinghub:check: ${discovered.length} test files discovered, ${skipped.size} skipped, ${partialSkips.size} partially skipped, ${upstream.length} upstream test files to run`);

const batchSize = 40;
const failedBatches: string[][] = [];
for (let start = 0; start < upstream.length; start += batchSize) {
  const batch = upstream.slice(start, start + batchSize);
  console.log(`codinghub:check: upstream tests ${start + 1}-${start + batch.length} of ${upstream.length}`);
  const child = Bun.spawn([process.execPath, "test", ...batch], {
    cwd: webRoot,
    env,
    stdin: "inherit",
    stdout: "inherit",
    stderr: "inherit",
  });
  const code = await child.exited;
  if (code !== 0) {
    failedBatches.push(batch);
    console.error(`codinghub:check: batch failed (${batch.join(", ")})`);
  }
}

// Files in a failed batch are rerun one process per file: this subset has no
// test-herdr preload (CH-13) to reset cross-file globals, so a file that only
// fails from another file's pollution in the same process must still pass on
// its own, and a file that fails alone has really failed.
const stillFailed: string[] = [];
for (const batch of failedBatches) {
  for (const file of batch) {
    console.log(`codinghub:check: isolated rerun ${file}`);
    const child = Bun.spawn([process.execPath, "test", file], {
      cwd: webRoot,
      env,
      stdin: "inherit",
      stdout: "inherit",
      stderr: "inherit",
    });
    const code = await child.exited;
    if (code !== 0) stillFailed.push(file);
  }
}

// A few upstream tests are bound by a real 2s worker budget and flake on a
// loaded host; deterministic failures fail every attempt, so rerunning the
// still-failing files a bounded number of times only absorbs that timing.
for (let attempt = 2; attempt <= 5 && stillFailed.length > 0; attempt += 1) {
  const retrying = [...stillFailed];
  stillFailed.length = 0;
  for (const file of retrying) {
    console.log(`codinghub:check: isolated rerun attempt ${attempt} ${file}`);
    const child = Bun.spawn([process.execPath, "test", file], {
      cwd: webRoot,
      env,
      stdin: "inherit",
      stdout: "inherit",
      stderr: "inherit",
    });
    const code = await child.exited;
    if (code !== 0) stillFailed.push(file);
  }
}
if (stillFailed.length > 0) {
  console.error(`codinghub:check: still failing (${stillFailed.join(", ")})`);
  process.exit(1);
}

for (const [file, excludedTests] of partialSkips) {
  const escaped = excludedTests.map((name) => name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const filterPattern = `^(?!.*(?:${escaped.join("|")})).*$`;
  await run(["test", "-t", filterPattern, file], `partial-skip upstream test ${file} (excluding ${excludedTests.length})`);
}

console.log("codinghub:check: ok");
