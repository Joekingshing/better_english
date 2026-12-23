import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BLOCK_ID,
  CLIPBOARD_RESTORE_MS,
  DEFAULT_EXPANDED_PX,
  DOUBLE_ENTER_MS,
  FOCUS_HANDOFF_MS,
  PASTE_GAP_MS,
  PROTOCOL_VERSION,
  RAIL_PX,
} from "../../shared/protocol";
import type {
  FocusedPaneInfo,
  HerdrHost,
  HostExecResult,
  HostTimer,
  HostWebSocket,
  InstallBins,
  PaneSummary,
  ToastNotification,
} from "../../shared/herdr-host";
import {
  CoachComposerController,
  sanitizeForPtyInjection,
} from "./controller";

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
  nowMs = 1_000_000;
  currentSettings: Record<string, unknown> = {};
  currentLayout: unknown = {
    id: "root",
    children: [{ id: BLOCK_ID, size: { px: DEFAULT_EXPANDED_PX } }],
  };
  currentUpdates: { app: { version: string } } | null = {
    app: { version: "0.1.21" },
  };
  currentPlatform: "macos" | "windows" | "linux" = "macos";
  currentFocused: FocusedPaneInfo | null = {
    space: "space-1",
    tab: "tab-1",
    pane: "pane-1",
    terminal: "term-1",
  };
  currentPanes: PaneSummary[] = [
    {
      pane: "pane-1",
      terminal: "term-1",
      title: "Antigravity CLI",
      name: null,
      app: "agy",
      program: { key: "agy", name: "Antigravity" },
    },
  ];
  clipboardValue: string | undefined = "existing clipboard text";
  readonly clipboardWrites: string[] = [];
  readonly toasts: ToastNotification[] = [];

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
  now(): number {
    return this.nowMs;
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
  focused(): FocusedPaneInfo | null {
    return this.currentFocused;
  }
  panes(): PaneSummary[] {
    return this.currentPanes;
  }
  readClipboard(): string | undefined {
    return this.clipboardValue;
  }
  writeClipboard(text: string): void {
    this.clipboardValue = text;
    this.clipboardWrites.push(text);
  }
  notifyToast(n: ToastNotification): void {
    this.toasts.push(n);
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
  for (let i = 0; i < 8; i++) {
    await Promise.resolve();
  }
}

async function bootAuthenticated(
  host: FakeHerdrHost,
  controller: CoachComposerController,
): Promise<void> {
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
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail: null,
    },
  });
  await flushMicrotasks();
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
        backend: "deepseek",
        model: "deepseek-flash",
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
    host.lastWs!.failRead(new Error("socket closed by daemon"));
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.health, "error");
    assert.match(snap.detail ?? "", /herdr-coach sync/);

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

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onFocusInput: () => focusedInput++,
      onBlurInput: () => blurredInput++,
    });
    controller.init();
    await flushMicrotasks();

    assert.ok(controller.getSnapshot().badges.includes("Herdr too old"));

    controller.setInputFocused(true);
    host.emitCommand("toggle");
    await flushMicrotasks();

    assert.ok(
      host.ranCommands.some(
        (c) => c.name === "layout.resize" && c.args?.id === BLOCK_ID && c.args?.px === RAIL_PX,
      ),
    );
    assert.ok(
      host.ranCommands.some(
        (c) => c.name === "pane.focus" && c.args?.pane === "pane-1",
      ),
    );
    assert.equal(blurredInput, 1);

    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "layout.resize",
      args: { id: BLOCK_ID, px: DEFAULT_EXPANDED_PX },
    });
    const focusTimer = host.scheduledTimers.at(-1);
    assert.ok(focusTimer);
    focusTimer.fn();
    assert.equal(focusedInput, 1);

    controller.setInputFocused(false);
    const beforeCount = host.ranCommands.length;
    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.equal(host.ranCommands.length, beforeCount);
    assert.equal(focusedInput, 2);

    host.emitCommand("toggle");
    await flushMicrotasks();
    assert.ok(
      host.ranCommands.some(
        (c) => c.name === "layout.resize" && c.args?.px === RAIL_PX,
      ),
    );

    await controller.close();
  });

  it("runs one debounced ensure self-heal on unexpected WebSocket drop", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    await bootAuthenticated(host, controller);

    assert.equal(controller.getSnapshot().health, "ready");
    assert.equal(host.execCalls.length, 1);

    host.lastWs!.failRead(new Error("EOF"));
    await flushMicrotasks();

    const healTimer = host.scheduledTimers.find((t) => !t.cancelled);
    assert.ok(healTimer);
    healTimer.fn();
    await flushMicrotasks();
    assert.equal(host.execCalls.length, 2);

    await controller.close();
  });

  it("tracks last-focused terminal pane badge (agy / claude) and preserves it while composer has focus", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    await bootAuthenticated(host, controller);

    assert.equal(controller.getSnapshot().targetLabel, "agy");

    // User switches to a Claude Code pane
    host.currentFocused = {
      space: "space-1",
      tab: "tab-2",
      pane: "pane-2",
      terminal: "term-2",
    };
    host.currentPanes = [
      {
        pane: "pane-2",
        terminal: "term-2",
        title: "Claude Code",
        name: null,
        app: null,
        program: { key: "claude", name: "Claude Code" },
      },
    ];
    controller.syncFocusedTarget();
    assert.equal(controller.getSnapshot().targetLabel, "claude");

    // Focus moves into coach-composer (focused().terminal becomes null): must preserve last target!
    host.currentFocused = {
      space: "space-1",
      tab: "tab-2",
      pane: null,
      terminal: null,
    };
    controller.syncFocusedTarget();
    assert.equal(controller.getSnapshot().targetLabel, "claude");

    await controller.close();
  });

  it("streams Prompt Coaching deltas, drops mismatched request_id frames, and arms 600ms Double-Enter", async () => {
    const host = new FakeHerdrHost();
    let inputVal = "";
    let blurred = 0;

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onSetInputValue: (v) => {
        inputVal = v;
      },
      onBlurInput: () => {
        blurred++;
      },
    });
    await bootAuthenticated(host, controller);

    // Typing updates draft without auto-triggering coaching
    controller.onDraftChanged("请帮我重构 重连逻辑");
    await flushMicrotasks();
    assert.equal(host.lastWs!.sent.length, 1); // only auth frame

    // Enter triggers Beat 1 (coach.request)
    controller.handleEnter();
    await flushMicrotasks();
    assert.equal(host.lastWs!.sent.length, 2);
    const req = JSON.parse(host.lastWs!.sent[1]);
    assert.equal(req.type, "coach.request");
    assert.equal(req.draft, "请帮我重构 重连逻辑");
    const reqId: number = req.request_id;
    assert.equal(controller.getSnapshot().coachPhase, "loading");

    // Stale frame with mismatched request_id must be ignored
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: reqId + 999,
      status: "natural",
    });
    host.lastWs!.pushIncoming({
      type: "coach.rewrite_delta",
      request_id: reqId + 999,
      delta: "WRONG STALE REWRITE",
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().coachPhase, "loading");
    assert.equal(controller.getSnapshot().previewRewrite, "");

    // Matching streaming frames arrive progressively
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: reqId,
      status: "rewrite",
    });
    host.lastWs!.pushIncoming({
      type: "coach.rewrite_delta",
      request_id: reqId,
      delta: "Refactor the reconnection ",
    });
    host.lastWs!.pushIncoming({
      type: "coach.rewrite_delta",
      request_id: reqId,
      delta: "logic.",
    });
    host.lastWs!.pushIncoming({
      type: "coach.chip",
      request_id: reqId,
      zh: "重连逻辑",
      en: "reconnection logic",
    });
    host.lastWs!.pushIncoming({
      type: "coach.note",
      request_id: reqId,
      text: "用 reconnection logic 表达更自然",
    });
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.coachPhase, "streaming");
    assert.equal(snap.previewRewrite, "Refactor the reconnection logic.");
    assert.deepEqual(snap.chips, [{ zh: "重连逻辑", en: "reconnection logic" }]);
    assert.deepEqual(snap.notes, ["用 reconnection logic 表达更自然"]);

    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: reqId,
      status: "rewrite",
      preview_rewrite: "Refactor the reconnection logic.",
      final_rewrite: "Refactor the reconnection logic.",
      rewrite_segments: [{ text: "Refactor the reconnection logic.", changed: false }],
      chips: [{ zh: "重连逻辑", en: "reconnection logic" }],
      notes: ["用 reconnection logic 表达更自然"],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 420, total: 880 },
    });
    await flushMicrotasks();

    snap = controller.getSnapshot();
    assert.equal(snap.coachPhase, "ready");
    assert.equal(snap.coachFresh, true);
    assert.equal(snap.hasRewrite, true);
    assert.equal(snap.primaryLabel, "Accept & Send");
    assert.equal(snap.primaryHint, "↵↵");

    // Beat 2a: First Enter arms 600ms Double-Enter without sending
    controller.handleEnter();
    snap = controller.getSnapshot();
    assert.equal(snap.enterArmed, true);
    assert.equal(snap.primaryLabel, "Press Enter again to send");
    assert.equal(host.clipboardWrites.length, 0);

    // Letting 600ms window expire disarms without sending
    const armTimer = host.scheduledTimers.find((t) => !t.cancelled && t.ms === DOUBLE_ENTER_MS);
    assert.ok(armTimer);
    host.nowMs += DOUBLE_ENTER_MS + 10;
    armTimer.fn();
    assert.equal(controller.getSnapshot().enterArmed, false);
    assert.equal(controller.getSnapshot().primaryLabel, "Accept & Send");

    // Now press Enter twice within 600ms -> injects final_rewrite
    controller.handleEnter();
    assert.equal(controller.getSnapshot().enterArmed, true);
    host.nowMs += 250;
    controller.handleEnter();
    await flushMicrotasks();

    assert.equal(host.clipboardWrites[0], "Refactor the reconnection logic.");
    assert.equal(inputVal, "");
    assert.equal(blurred, 1);
    // Block MUST NOT auto-collapse on send
    assert.equal(
      host.ranCommands.some((c) => c.name === "layout.resize" && c.args?.px === RAIL_PX),
      false,
    );

    await controller.close();
  });

  it("handles Natural status (sends original draft), Tab Apply to Edit, editing cancel/stale, Esc, and Send Raw", async () => {
    const host = new FakeHerdrHost();
    host.currentPlatform = "windows";
    let inputVal = "";
    let focused = 0;
    let blurred = 0;

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onSetInputValue: (v) => {
        inputVal = v;
      },
      onFocusInput: () => {
        focused++;
      },
      onBlurInput: () => {
        blurred++;
      },
    });
    await bootAuthenticated(host, controller);
    assert.equal(controller.getSnapshot().sendRawHint, "Ctrl+↵");

    // 1. Natural English draft -> Send Natural sends original draft
    const naturalDraft = "Add a regression test for the streaming parser.";
    controller.onDraftChanged(naturalDraft);
    controller.handleEnter();
    await flushMicrotasks();
    const natReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: natReqId,
      status: "natural",
    });
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: natReqId,
      status: "natural",
      preview_rewrite: "",
      final_rewrite: "",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 300, total: 350 },
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().primaryLabel, "Send Natural");
    assert.equal(controller.getSnapshot().hasRewrite, false);
    controller.handleEnter();
    host.nowMs += 100;
    controller.handleEnter();
    assert.equal(host.clipboardWrites.at(-1), naturalDraft);

    // 2. Editing during streaming cancels in-flight request
    controller.onDraftChanged("fix bug");
    controller.handleEnter();
    await flushMicrotasks();
    const cancelReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: cancelReqId,
      status: "rewrite",
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().coachPhase, "streaming");

    controller.onDraftChanged("fix bug in parser");
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().coachPhase, "idle");
    const cancelMsg = JSON.parse(host.lastWs!.sent.at(-1)!);
    assert.deepEqual(cancelMsg, {
      type: "request.cancel",
      lane: "coach",
      request_id: cancelReqId,
    });

    // 3. Coaching ready -> Tab Apply to Edit copies rewrite into TextareaState & marks dirty
    controller.handleEnter();
    await flushMicrotasks();
    const tabReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: tabReqId,
      status: "rewrite",
      preview_rewrite: "Fix the bug in the parser.",
      final_rewrite: "Fix the bug in the parser.",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 200, total: 400 },
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().hasRewrite, true);
    controller.handleApplyToEdit();
    assert.equal(inputVal, "Fix the bug in the parser.");
    assert.equal(focused, 1);
    assert.equal(controller.getSnapshot().coachFresh, false);
    assert.equal(controller.getSnapshot().coachStale, true);
    assert.equal(controller.getSnapshot().hasRewrite, false);
    assert.equal(controller.getSnapshot().primaryLabel, "Coach");

    // 4. Editing post-result dims card stale & disarms Enter
    controller.handleEnter();
    await flushMicrotasks();
    const staleReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: staleReqId,
      status: "rewrite",
      preview_rewrite: "Fix the bug in the streaming parser.",
      final_rewrite: "Fix the bug in the streaming parser.",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 200, total: 400 },
    });
    await flushMicrotasks();
    controller.handleEnter(); // arm
    assert.equal(controller.getSnapshot().enterArmed, true);
    controller.onDraftChanged("Fix the bug in the parser and add tests");
    assert.equal(controller.getSnapshot().enterArmed, false);
    assert.equal(controller.getSnapshot().coachStale, true);
    assert.equal(controller.getSnapshot().coachFresh, false);

    // 5. Esc cancels in-flight keeping draft intact; Esc when idle blurs back to terminal without collapsing
    controller.handleEnter();
    await flushMicrotasks();
    const escReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    assert.equal(controller.getSnapshot().coachPhase, "loading");
    const blursBefore = blurred;
    controller.handleEscape();
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().coachPhase, "idle");
    assert.equal(controller.getSnapshot().draft, "Fix the bug in the parser and add tests");
    assert.equal(blurred, blursBefore); // did NOT blur when cancelling in-flight
    assert.deepEqual(JSON.parse(host.lastWs!.sent.at(-1)!), {
      type: "request.cancel",
      lane: "coach",
      request_id: escReqId,
    });

    // Second Esc (now idle) blurs back to terminal keeping unsent draft intact and NEVER collapsing
    controller.handleEscape();
    assert.equal(blurred, blursBefore + 1);
    assert.equal(controller.getSnapshot().draft, "Fix the bug in the parser and add tests");
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "pane.focus",
      args: { pane: "pane-1" },
    });
    assert.equal(
      host.ranCommands.some((c) => c.name === "layout.resize" && c.args?.px === RAIL_PX),
      false,
    );

    // 6. Send Raw works even on backend error
    controller.handleEnter();
    await flushMicrotasks();
    const errReqId = JSON.parse(host.lastWs!.sent.at(-1)!).request_id;
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: errReqId,
      error_class: "auth_failed",
      message: "Invalid API key",
      hint: "Check DEEPSEEK_API_KEY",
      retryable: false,
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().coachPhase, "error");
    controller.handleSendRaw();
    assert.equal(host.clipboardWrites.at(-1), "Fix the bug in the parser and add tests");

    await controller.close();
  });

  it("sanitizes PTY escape/C0 bytes and runs the exact 35ms -> paste -> 200ms -> enter -> 120ms clipboard restore sequence", async () => {
    assert.equal(
      sanitizeForPtyInjection("\x1b[201~break\x00\x07line1\r\nline2\rline3\tkeep"),
      "[201~breakline1\nline2\nline3\tkeep",
    );

    const host = new FakeHerdrHost();
    host.clipboardValue = "original user clip";
    let inputVal = "dirty";
    let blurred = 0;

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onSetInputValue: (v) => {
        inputVal = v;
      },
      onBlurInput: () => {
        blurred++;
      },
    });
    await bootAuthenticated(host, controller);

    controller.onDraftChanged("hello\x1b[201~\r\nworld\t!");
    controller.handleSendRaw();

    // Immediately: sanitized text written to clipboard, draft cleared, blurred, target pane focused
    assert.equal(host.clipboardWrites.length, 1);
    assert.equal(host.clipboardWrites[0], "hello[201~\nworld\t!");
    assert.equal(inputVal, "");
    assert.equal(controller.getSnapshot().draft, "");
    assert.equal(blurred, 1);
    assert.deepEqual(host.ranCommands, [
      { name: "pane.focus", args: { pane: "pane-1" } },
    ]);

    // Step 1: 35ms focus handoff -> terminal.paste
    const tFocus = host.scheduledTimers.at(-1)!;
    assert.equal(tFocus.ms, FOCUS_HANDOFF_MS);
    tFocus.fn();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "terminal.paste",
      args: undefined,
    });

    // Step 2: 200ms PASTE_GAP -> terminal.send_key(enter)
    const tPasteGap = host.scheduledTimers.at(-1)!;
    assert.equal(tPasteGap.ms, PASTE_GAP_MS);
    tPasteGap.fn();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "terminal.send_key",
      args: { keys: "enter", terminal: "term-1" },
    });

    // Step 3: 120ms clipboard restore -> restores original plain-text clipboard
    const tRestore = host.scheduledTimers.at(-1)!;
    assert.equal(tRestore.ms, CLIPBOARD_RESTORE_MS);
    tRestore.fn();
    assert.equal(host.clipboardWrites.length, 2);
    assert.equal(host.clipboardWrites[1], "original user clip");

    await controller.close();
  });

  it("opens Switch Coach Backend picker from Command Palette, sends backend.switch, and dismisses cleanly on Esc", async () => {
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
        backend: "deepseek",
        model: "deepseek-flash",
        lookup_paused: false,
        badges: [],
        detail: null,
        available_backends: [
          "auto",
          "antigravity",
          "deepseek",
          "openai",
          "gemini",
          "ollama",
          "llama-server",
          "my-gateway",
        ],
      },
    });
    await flushMicrotasks();

    // Collapse to rail first so we verify switch-backend expands to show the picker
    controller.collapse();
    assert.equal(controller.getSnapshot().collapsed, true);

    host.emitCommand("switch-backend");
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.backendPickerOpen, true);
    assert.equal(snap.collapsed, false);
    assert.ok(snap.availableBackends.includes("my-gateway"));

    // Pressing Esc closes the picker without blurring/sending
    controller.handleEscape();
    assert.equal(controller.getSnapshot().backendPickerOpen, false);

    // Reopen and pick `my-gateway` -> sends `backend.switch` WS frame
    host.emitCommand("switch-backend");
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().backendPickerOpen, true);

    controller.selectBackend("my-gateway");
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().backendPickerOpen, false);

    const lastSent = JSON.parse(host.lastWs!.sent.at(-1)!);
    assert.deepEqual(lastSent, {
      type: "backend.switch",
      backend: "my-gateway",
    });

    // Daemon confirms swap via status.update
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "my-gateway",
      model: "gw-mini",
      lookup_paused: false,
      badges: [],
      detail: null,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(snap.backend, "my-gateway");
    assert.equal(snap.model, "gw-mini");

    await controller.close();
  });

  it("sets amber warning health and emits a debounced parse-error toast on config_warning, re-arming after recovery", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    await bootAuthenticated(host, controller);
    assert.equal(host.toasts.length, 0);

    // Invalid config.toml hot-reload broadcast
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "warning",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      config_warning: "config.toml parse error: expected '=' at line 3",
      badges: [],
      detail: "config.toml parse error: expected '=' at line 3",
    });
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.health, "warning");
    assert.equal(
      snap.configWarning,
      "config.toml parse error: expected '=' at line 3",
    );
    assert.equal(host.toasts.length, 1);
    assert.equal(host.toasts[0].level, "warning");
    assert.match(host.toasts[0].body ?? "", /config\.toml parse error/);

    // Duplicate identical warning does not spam toasts
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "warning",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      config_warning: "config.toml parse error: expected '=' at line 3",
      badges: [],
      detail: "config.toml parse error: expected '=' at line 3",
    });
    await flushMicrotasks();
    assert.equal(host.toasts.length, 1);

    // Valid edit clears config_warning
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "ollama",
      model: "qwen3:4b",
      lookup_paused: false,
      config_warning: null,
      badges: [],
      detail: null,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(snap.health, "ready");
    assert.equal(snap.configWarning, null);

    // Subsequent broken edit emits a fresh warning toast
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "warning",
      backend: "ollama",
      model: "qwen3:4b",
      lookup_paused: false,
      config_warning: "Plaintext `api_key` is not allowed in config.toml.",
      badges: [],
      detail: "Plaintext `api_key` is not allowed in config.toml.",
    });
    await flushMicrotasks();
    assert.equal(host.toasts.length, 2);
    assert.match(host.toasts[1].body ?? "", /api_key/);

    await controller.close();
  });

  it("persists resized height and lookup pause via state.update and hydrates from auth.ok on reconnect", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    await bootAuthenticated(host, controller);

    controller.onBlockResized(900, 292);
    await flushMicrotasks();
    assert.deepEqual(JSON.parse(host.lastWs!.sent.at(-1)!), {
      type: "state.update",
      expanded_height_px: 292,
    });

    controller.toggleLookupPaused();
    await flushMicrotasks();
    assert.deepEqual(JSON.parse(host.lastWs!.sent.at(-1)!), {
      type: "state.update",
      lookup_paused: true,
    });

    // Simulate reconnect hydrating persisted state from auth.ok
    await controller.bootDaemon();
    await flushMicrotasks();
    host.lastWs!.pushIncoming({
      type: "auth.ok",
      protocol_version: PROTOCOL_VERSION,
      daemon_version: "0.1.0",
      min_herdr_version: "0.1.21",
      state: { lookup_paused: true, expanded_height_px: 292 },
      status: {
        health: "ready",
        backend: "deepseek",
        model: "deepseek-flash",
        lookup_paused: true,
        badges: [],
        detail: null,
      },
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().lookupPaused, true);
    assert.equal(controller.getSnapshot().rememberedExpandedPx, 292);

    controller.collapse();
    controller.expand();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "layout.resize",
      args: { id: BLOCK_ID, px: 292 },
    });

    await controller.close();
  });

  it("renders compatibility and lifecycle rail badges (Herdr too old with no upper bound, protocol_mismatch sync badge, sync-needed, and update-available)", async () => {
    // 1. Outdated Herdr (< 0.1.21) shows "Herdr too old"
    const oldHost = new FakeHerdrHost();
    oldHost.currentUpdates = { app: { version: "0.1.20" } };
    const oldCtrl = new CoachComposerController(oldHost, DEFAULT_BINS);
    oldCtrl.init();
    await flushMicrotasks();
    assert.ok(oldCtrl.getSnapshot().badges.includes("Herdr too old"));

    // 2. Newer Herdr (no upper bound, e.g. 2.5.0) shows NO "Herdr too old" badge
    const futureHost = new FakeHerdrHost();
    futureHost.currentUpdates = { app: { version: "2.5.0" } };
    const futureCtrl = new CoachComposerController(futureHost, DEFAULT_BINS);
    futureCtrl.init();
    await flushMicrotasks();
    assert.ok(!futureCtrl.getSnapshot().badges.includes("Herdr too old"));

    // 3. protocol_mismatch always surfaces "run herdr-coach sync" in both detail and badges (even if message omits it)
    futureHost.lastWs!.pushIncoming({
      type: "auth.error",
      code: "protocol_mismatch",
      message: "version mismatch",
    });
    futureHost.lastWs!.failRead(new Error("closed"));
    await flushMicrotasks();
    let snap = futureCtrl.getSnapshot();
    assert.equal(snap.health, "error");
    assert.match(snap.detail ?? "", /run herdr-coach sync/);
    assert.ok(
      snap.badges.includes("run herdr-coach sync"),
      `expected "run herdr-coach sync" badge, got: ${JSON.stringify(snap.badges)}`,
    );

    // 4. Reconnecting with auth.ok clears protocol_mismatch badge and surfaces daemon sync-needed & update-available badges
    await futureCtrl.bootDaemon();
    await flushMicrotasks();
    futureHost.lastWs!.pushIncoming({
      type: "auth.ok",
      protocol_version: PROTOCOL_VERSION,
      daemon_version: "0.1.0",
      min_herdr_version: "0.1.21",
      state: { lookup_paused: false, expanded_height_px: 216 },
      status: {
        health: "ready",
        backend: "deepseek",
        model: "deepseek-flash",
        lookup_paused: false,
        badges: ["Herdr updated — sync needed", "herdr-coach update available"],
        detail: null,
      },
    });
    await flushMicrotasks();

    snap = futureCtrl.getSnapshot();
    assert.ok(!snap.badges.includes("run herdr-coach sync"));
    assert.ok(snap.badges.includes("Herdr updated — sync needed"));
    assert.ok(snap.badges.includes("herdr-coach update available"));

    await oldCtrl.close();
    await futureCtrl.close();
  });
});
