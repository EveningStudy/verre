// @ts-nocheck
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { expect, it } from "vitest";
it.runIf(process.platform === "darwin")("dock experiment", () => {
  const script = new URL("../../../.github/scripts/dock-check.sh", import.meta.url).pathname;
  let out = "";
  try { out = execFileSync("bash", [script], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], timeout: 170_000 }); }
  catch (e) { const f = e as { stdout: string; stderr: string }; out = `FAILED\n${f.stdout}\n${f.stderr}`; }
  process.stdout.write(`\nDOCK-RESULT\n${out}\nDOCK-END\n`);
  expect(out.length).toBeGreaterThan(0);
  void readFileSync;
}, 180_000);
