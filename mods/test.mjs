import { build } from "esbuild";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

function findTestFiles(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === "dist") continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) findTestFiles(full, out);
    else if (entry.name.endsWith(".test.ts")) out.push(full);
  }
  return out;
}

const testFiles = findTestFiles(__dirname).sort();
if (testFiles.length === 0) {
  console.error("No *.test.ts files found under mods/");
  process.exit(1);
}

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "herdr-coach-mod-tests-"));
try {
  const built = [];
  for (let i = 0; i < testFiles.length; i++) {
    const outFile = path.join(tmpDir, `test-${i}-${path.basename(testFiles[i], ".ts")}.mjs`);
    await build({
      entryPoints: [testFiles[i]],
      outfile: outFile,
      bundle: true,
      format: "esm",
      platform: "node",
      target: "node20",
      external: ["node:*"],
      logLevel: "silent",
    });
    built.push(outFile);
  }

  const res = spawnSync(process.execPath, ["--test", ...built], {
    stdio: "inherit",
  });
  process.exit(res.status ?? 1);
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
