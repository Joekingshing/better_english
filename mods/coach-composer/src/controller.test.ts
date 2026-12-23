import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BLOCK_ID,
  DEFAULT_EXPANDED_PX,
  PROTOCOL_VERSION,
  RAIL_PX,
} from "../../shared/protocol";
import type {
  HerdrHost,
  HostExecResult,
  HostTimer,
  HostWebSocket,
  InstallBins,
} from "../../shared/herdr-host";
import { CoachComposerController } from "./controller";

class FakeWebSocket implements HostWebSocket {
  readonly sent: string[] = [];
  closed = false;
  private queue: (string | Error)[] = [];
  private waiter: ((value: string | Error) => void) | null = null;

  pushIncoming(frame: unknown): void {
    const raw = typeof frame === "string" ? frame : JSON.stringify(frame);
    if (this.waiter) {
      const resolve = this.waiter;
      this.waiter = null;
      resolve(raw);
    } else {
      this.queue.push(raw);
    }
  }

  failRead(err: Error): void {
    if (this.waiter) {
      const resolve = this.waiter;
      this.waiter = null;
      resolve(err);
    } else {
      this.queue.push(err);
    }
  }

  async read(): Promise<string> {
    const next =
      this.queue.length > 0
        ? this.queue.shift()!
        : await new Promise<string | Error>((resolve) => {
            this.waiter = resolve;
          });
    if (next instanceof Error) throw next;
    return next;
  }

  async write(data: string): Promise<void> {
    this.sent.push(data);
  }

  async close(): Promise<void> {
    this.closed = true;
    this.failRead(new Error("socket closed"));
  }
}

class FakeHerdrHost implements HerdrHost {
  isChecking = false;
  currentSettings: Record<string, unknown> = {};
  currentLayout: unknown = {
    id: "root",
    children: [{ id: BLOCK_ID, size: { px: DEFAULT_EXPANDED_PX } }],
  };
  currentUpdates: { app: { version: string } } | null = {
    app: { version: "0.1.21" },
  };
  currentPlatform: "macos" | "windows" | "linux" = "macos";

  readonly ranCommands: { name: string; args?: Record<string, unknown> }[] = [];
  readonly execCalls: { command: string; args?: string[] }[] = [];
  readonly connectedUrls: string[] = [];
  readonly scheduledTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];
  renderNotifications = 0;

  execHandler: (
    command: string,
    args?: string[],
  ) => Promise<HostExecResult> = async () => ({
    code: 0,
    stdout: JSON.stringify({
      port: 49152,
      token: "a".repeat(64),
      protocol_version: PROTOCOL_VERSION,
    }),
    stderr: "",
  });

  wsFactory: (url: string) => FakeWebSocket = () => new FakeWebSocket();
  lastWs: FakeWebSocket | null = null;

  private pendingCommands: string[] = [];
  private commandWaiter: ((cmd: string) => void) | null = null;

  emitCommand(cmd: string): void {
    if (this.commandWaiter) {
      const resolve = this.commandWaiter;
      this.commandWaiter = null;
      resolve(cmd);
    } else {
      this.pendingCommands.push(cmd);
    }
  }

  checking(): boolean {
    return this.isChecking;
  }
  settings(): Record<string, unknown> {
    return this.currentSettings;
  }
  layout(): unknown {
    return this.currentLayout;
  }
  updates(): { app: { version: string } } | null {
    return this.currentUpdates;
  }
  platform(): "macos" | "windows" | "linux" {
    return this.currentPlatform;
  }
  run(name: string, args?: Record<string, unknown>): void {
    this.ranCommands.push({ name, args });
    if (name === "layout.resize" && args?.id === BLOCK_ID && typeof args.px === "number") {
      this.currentLayout = {
        id: "root",
        children: [{ id: BLOCK_ID, size: { px: args.px } }],
      };
    }
  }
  async exec(command: string, args?: string[]): Promise<HostExecResult> {
    this.execCalls.push({ command, args });
    return this.execHandler(command, args);
  }
  async connectWebSocket(url: string): Promise<HostWebSocket> {
    this.connectedUrls.push(url);
    const ws = this.wsFactory(url);
    this.lastWs = ws;
    return ws;
  }
  async nextCommand(): Promise<string> {
    if (this.pendingCommands.length > 0) {
      return this.pendingCommands.shift()!;
    }
    return new Promise<string>((resolve) => {
      this.commandWaiter = resolve;
    });
  }
  spawn(task: () => Promise<void>): void {
    void task();
  }
  scheduleAfter(ms: number, fn: () => void): HostTimer {
    const entry = { ms, fn, cancelled: false };
    this.scheduledTimers.push(entry);
    return {
      cancel() {
        entry.cancelled = true;
      },
    };
  }
  notifyRender(): void {
    this.renderNotifications++;
  }
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i++) {
    await Promise.resolve();
  }
}

const DEFAULT_BINS: InstallBins = {
  hostBin: "/Users/dev/.local/bin/herdr-coach",
  wslBin: null,
};

const WINDOWS_BINS: InstallBins = {
  hostBin: "C:\\Users\\dev\\AppData\\Local\\Programs\\herdr-coach\\herdr-coach.exe",
  wslBin: "/mnt/c/Users/dev/AppData/Local/Programs/herdr-coach/herdr-coach.exe",
};

describe("CoachComposerController (Seam 3: HerdrHost)", () => {
  it("keeps init() strictly check-safe when checking() is true", async () => {
    const host = new FakeHerdrHost();
    host.isChecking = true;

    const controller = new CoachComposerController(host, DEFAULT_BINS);
    controller.init();
    await flushMicrotasks();

    assert.equal(host.execCalls.length, 0);
    assert.equal(host.connectedUrls.length, 0);
    assert.equal(host.scheduledTimers.length, 0);
    assert.equal(host.ranCommands.length, 0);
  });

  it("invokes WSL_BIN when settings().wsl is active and HOST_BIN otherwise, then completes WS auth", async () => {
    const host = new FakeHerdrHost();
    host.currentSettings = { wsl: "Ubuntu" };

    const controller = new CoachComposerController(host, WINDOWS_BINS);
    controller.init();
    await flushMicrotasks();

    assert.deepEqual(host.execCalls, [
      { command: WINDOWS_BINS.wslBin, args: ["ensure"] },
    ]);
    assert.deepEqual(host.connectedUrls, ["ws://127.0.0.1:49152"]);
    assert.ok(host.lastWs);
    assert.deepEqual(JSON.parse(host.lastWs.sent[0]), {
      type: "auth",
      token: "a".repeat(64),
      protocol_version: PROTOCOL_VERSION,
      client: "coach-composer",
    });

    host.lastWs.pushIncoming({
      type: "auth.ok",
      protocol_version: PROTOCOL_VERSION,
      daemon_version: "0.1.0",
      min_herdr_version: "0.1.21",
      state: { lookup_paused: true, expanded_height_px: 240 },
      status: {
        health: "ready",
        backend: "walking-skeleton",
        model: "",
        lookup_paused: true,
        badges: [],
        detail: "Companion Daemon connected",
      },
    });
    await flushMicrotasks();

    const snap = controller.getSnapshot();
    assert.equal(snap.health, "ready");
    assert.equal(snap.connected, true);
    assert.equal(snap.lookupPaused, true);
    assert.equal(snap.rememberedExpandedPx, 240);

    // Non-WSL falls back to HOST_BIN
    const nativeHost = new FakeHerdrHost();
    nativeHost.currentSettings = {};
    const nativeController = new CoachComposerController(nativeHost, WINDOWS_BINS);
    nativeController.init();
    await flushMicrotasks();
    assert.deepEqual(nativeHost.execCalls, [
      { command: WINDOWS_BINS.hostBin, args: ["ensure"] },
    ]);

    await controller.close();
    await nativeController.close();
  });

  it("surfaces protocol_mismatch sync hint and applies status.update broadcasts", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    controller.init();
    await flushMicrotasks();

    host.lastWs!.pushIncoming({
      type: "auth.error",
      code: "protocol_mismatch",
      message: "Protocol version mismatch; run herdr-coach sync",
    });
    // Daemon immediately closes the socket after sending auth.error; the resulting
    // read error must NOT clobber the protocol_mismatch sync hint.
    host.lastWs!.failRead(new Error("socket closed by daemon"));
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.health, "error");
    assert.match(snap.detail ?? "", /herdr-coach sync/);

    // Reconnect and verify status.update broadcast updates rail status
    await controller.bootDaemon();
    await flushMicrotasks();
    host.lastWs!.pushIncoming({
      type: "auth.ok",
      protocol_version: PROTOCOL_VERSION,
      daemon_version: "0.1.0",
      min_herdr_version: "0.1.21",
      state: { lookup_paused: false, expanded_height_px: 216 },
      status: {
        health: "warming",
        backend: "auto",
        model: "",
        lookup_paused: false,
        badges: [],
        detail: "Warming up",
      },
    });
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "antigravity",
      model: "gemini-helium",
      lookup_paused: false,
      badges: ["Herdr updated — sync needed"],
      detail: "Connected",
    });
    await flushMicrotasks();

    snap = controller.getSnapshot();
    assert.equal(snap.health, "ready");
    assert.equal(snap.backend, "antigravity");
    assert.equal(snap.model, "gemini-helium");
    assert.deepEqual(snap.badges, ["Herdr updated — sync needed"]);

    await controller.close();
  });

  it("toggles fold-to-rail (34px <-> 216px) via coach-composer.toggle and checks min_herdr_version", async () => {
    const host = new FakeHerdrHost();
    host.currentUpdates = { app: { version: "0.1.20" } };
    let focusedInput = 0;
    let blurredInput = 0;
    let focusedTerminal = 0;

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onFocusInput: () => focusedInput++,
      onBlurInput: () => blurredInput++,
      onFocusTargetPane: () => focusedTerminal++,
    });
    controller.init();
    await flushMicrotasks();

    assert.ok(controller.getSnapshot().badges.includes("Herdr too old"));

    // Starts expanded (216px) and input focused -> toggle collapses to 34px rail
    controller.setInputFocused(true);
    host.emitCommand("toggle");
    await flushMicrotasks();

    assert.deepEqual(host.ranCommands.at(-1), {
      name: "layout.resize",
      args: { id: BLOCK_ID, px: RAIL_PX },
    });
    assert.equal(blurredInput, 1);
    assert.equal(focusedTerminal, 1);

    // Toggle again from collapsed 34px -> expands to 216px and schedules focus
    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "layout.resize",
      args: { id: BLOCK_ID, px: DEFAULT_EXPANDED_PX },
    });
    // Fire focus timer
    const focusTimer = host.scheduledTimers.at(-1);
    assert.ok(focusTimer);
    focusTimer.fn();
    assert.equal(focusedInput, 1);

    // Expanded while terminal is focused (input NOT focused) -> focuses input without collapsing
    controller.setInputFocused(false);
    const beforeCount = host.ranCommands.length;
    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.equal(host.ranCommands.length, beforeCount);
    assert.equal(focusedInput, 2);

    // Repeating toggle immediately (e.g., unfocused window / Command Palette) collapses to 34px rail
    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "layout.resize",
      args: { id: BLOCK_ID, px: RAIL_PX },
    });

    await controller.close();
  });

  it("runs one debounced ensure self-heal on unexpected WebSocket drop", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    controller.init();
    await flushMicrotasks();

    host.lastWs!.pushIncoming({
      type: "auth.ok",
      protocol_version: PROTOCOL_VERSION,
      daemon_version: "0.1.0",
      min_herdr_version: "0.1.21",
      state: { lookup_paused: false, expanded_height_px: 216 },
      status: {
        health: "ready",
        backend: "walking-skeleton",
        model: "",
        lookup_paused: false,
        badges: [],
        detail: "Connected",
      },
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "ready");
    assert.equal(host.execCalls.length, 1);

    // Drop the socket
    host.lastWs!.failRead(new Error("EOF"));
    await flushMicrotasks();

    // Schedules one debounced self-heal timer
    const healTimer = host.scheduledTimers.find((t) => !t.cancelled);
    assert.ok(healTimer);
    healTimer.fn();
    await flushMicrotasks();
    assert.equal(host.execCalls.length, 2);

    await controller.close();
  });
});
