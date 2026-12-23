#!/usr/bin/env node
// THROWAWAY PROTOTYPE — Ticket #9 (`herdr-coach ensure` equivalent)
// Spawns daemon.mjs fully detached (stdio: "ignore") so Herdr's exec() returns immediately.

import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import http from "node:http";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const started = Date.now();
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PROTO_HOME = path.join(os.homedir(), ".config", "herdr-coach-proto");
const RUNTIME_PATH = path.join(PROTO_HOME, "runtime.json");
const DAEMON_SCRIPT = path.join(__dirname, "daemon.mjs");

function checkHealth(port) {
  return new Promise((resolve) => {
    const req = http.get({ host: "127.0.0.1", port, path: "/health", timeout: 400 }, (res) => {
      res.resume();
      resolve(res.statusCode === 200);
    });
    req.on("error", () => resolve(false));
    req.on("timeout", () => { req.destroy(); resolve(false); });
  });
}

function readRuntime() {
  try { return JSON.parse(fs.readFileSync(RUNTIME_PATH, "utf8")); }
  catch { return null; }
}

async function main() {
  const existing = readRuntime();
  if (existing?.port && existing?.token && (await checkHealth(existing.port))) {
    process.stdout.write(JSON.stringify({
      port: existing.port,
      token: existing.token,
      protocol_version: existing.protocol_version ?? 1,
      reused: true,
      elapsed_ms: Date.now() - started,
    }) + "\n");
    process.exit(0);
  }

  fs.mkdirSync(PROTO_HOME, { recursive: true, mode: 0o700 });
  try { fs.unlinkSync(RUNTIME_PATH); } catch {}

  const child = spawn(process.execPath, [DAEMON_SCRIPT], {
    detached: true,
    stdio: "ignore",
    windowsHide: true,
  });
  child.unref();

  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const rt = readRuntime();
    if (rt?.port && rt?.token && (await checkHealth(rt.port))) {
      process.stdout.write(JSON.stringify({
        port: rt.port,
        token: rt.token,
        protocol_version: rt.protocol_version ?? 1,
        reused: false,
        elapsed_ms: Date.now() - started,
      }) + "\n");
      process.exit(0);
    }
    await new Promise((r) => setTimeout(r, 25));
  }

  process.stderr.write("Timed out waiting for herdr-coach-proto daemon\n");
  process.exit(1);
}

main();
