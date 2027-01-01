import { spawnSync } from "bun";
import path from "path";

const crateDir = import.meta.dir;
const bin = path.join(crateDir, "target", "release", "examples", "check_bmp");

const proc = spawnSync([bin], { stdout: "pipe", stderr: "inherit" });
if (proc.exitCode !== 0) {
  console.error(`Rust check_bmp exited with code ${proc.exitCode}`);
  process.exit(1);
}

const rustMap = new Map<number, boolean>();
for (const line of proc.stdout.toString().trim().split("\n")) {
  const [hex, flag] = line.split(" ");
  rustMap.set(parseInt(hex!, 16), flag === "1");
}

let checked = 0;
let jsBlankCount = 0;
let rustBlankCount = 0;
let mismatches = 0;
const mismatchSamples: string[] = [];

for (let cp = 0x0000; cp <= 0xffff; cp++) {
  if (cp >= 0xd800 && cp <= 0xdfff) continue;
  checked++;
  const jsBlank = String.fromCodePoint(cp).trim() === "";
  const rustBlank = rustMap.get(cp);
  if (jsBlank) jsBlankCount++;
  if (rustBlank) rustBlankCount++;
  if (rustBlank !== jsBlank) {
    mismatches++;
    if (mismatchSamples.length < 20) {
      mismatchSamples.push(
        `U+${cp.toString(16).toUpperCase().padStart(4, "0")}: JS=${jsBlank} RUST=${rustBlank}`,
      );
    }
  }
}

console.log(`Checked code points (U+0000..U+FFFF excluding surrogates): ${checked}`);
console.log(`JS blank count: ${jsBlankCount}, Rust blank count: ${rustBlankCount}`);
console.log(`Mismatches: ${mismatches}`);
if (mismatchSamples.length > 0) {
  console.log("Sample mismatches:", mismatchSamples.join(", "));
  process.exit(1);
}
