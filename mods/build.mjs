import { build } from "esbuild";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const distDir = path.join(__dirname, "dist");

const mods = [
  {
    name: "coach-composer",
    entry: path.join(__dirname, "coach-composer", "src", "index.ts"),
    external: ["gpui-kit", "gpui-base", "herdr", "websocket", "./install.js"],
  },
  {
    name: "coach-lookup",
    entry: path.join(__dirname, "coach-lookup", "src", "index.ts"),
    external: ["gpui-kit", "gpui-base", "herdr"],
  },
];

fs.rmSync(distDir, { recursive: true, force: true });

for (const mod of mods) {
  const outDir = path.join(distDir, mod.name);
  fs.mkdirSync(outDir, { recursive: true });
  await build({
    entryPoints: [mod.entry],
    outfile: path.join(outDir, "main.js"),
    bundle: true,
    format: "esm",
    platform: "neutral",
    target: "es2022",
    external: mod.external,
    mainFields: ["module", "main"],
    logLevel: "info",
  });
}
