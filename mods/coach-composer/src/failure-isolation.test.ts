import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BLOCK_ID,
  DEFAULT_EXPANDED_PX,
  LOOKUP_DEFAULT_SETTLE_MS,
  LOOKUP_QUOTA_COOLDOWN_MS,
  LOOKUP_TRANSIENT_DISMISS_MS,
  PROTOCOL_VERSION,
  SHARED_LOOKUP_STATE,
  type LookupSharedState,
} from "../../shared/protocol";
import type {
  AgentSummary,
  FocusedPaneInfo,
  HerdrHost,
  HostExecResult,
  HostTimer,
  HostWebSocket,
  InstallBins,
  OverlayWindowSpec,
  PaneSummary,
  TerminalRow,
  TerminalRowsSnapshot,
  ToastNotification,
  ViewportSize,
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

  sentFrames(): Record<string, unknown>[] {
    return this.sent.map((raw) => JSON.parse(raw) as Record<string, unknown>);
  }
}

function makeRow(text: string): TerminalRow {
  return {
    cells: Array.from(text).map((ch) => ({ text: ch, wide: false })),
    wrapped: false,
  };
}

class FakeResilienceHost implements HerdrHost {
  nowMs = 1_000_000;
  currentViewport: ViewportSize = { width: 1280, height: 800 };
  currentFocused: FocusedPaneInfo | null = {
    space: "space-1",
    tab: "tab-1",
    pane: "pane-1",
    terminal: "term-1",
    selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
  };
  currentPanes: PaneSummary[] = [
    {
      pane: "pane-1",
      terminal: "term-1",
      title: "Antigravity CLI",
      name: null,
      app: "agy",
      program: { key: "agy", name: "Antigravity", agent: true },
      scroll: { total: 20, offset: 0, len: 20, from_bottom: 0 },
    },
  ];
  currentAgents: AgentSummary[] = [
    { address: "term-1", pane: "pane-1", app: "agy" },
  ];
  rows: TerminalRow[] = [makeRow("idempotent retry behavior")];

  clipboardValue: string | undefined = "orig-clip";
  readonly clipboardWrites: string[] = [];
  readonly toasts: ToastNotification[] = [];
  readonly ranCommands: { name: string; args?: Record<string, unknown> }[] = [];
  readonly execCalls: { command: string; args?: string[] }[] = [];
  readonly openedOverlays: { id: string; spec: OverlayWindowSpec }[] = [];
  readonly closedOverlays: string[] = [];
  readonly sharedStore = new Map<string, unknown>();
  readonly afterTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];
  readonly everyTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];

  lastWs: FakeWebSocket | null = null;
  private nextOverlayId = 1;

  execHandler: (
    command: string,
    args?: string[],
  ) => Promise<HostExecResult> = async () => ({
    code: 0,
    stdout: JSON.stringify({
      port: 49300,
      token: "c".repeat(64),
      protocol_version: PROTOCOL_VERSION,
    }),
    stderr: "",
  });

  fireLastAfterTimer(expectedMs?: number): void {
    for (let i = this.afterTimers.length - 1; i >= 0; i--) {
      const t = this.afterTimers[i];
      if (!t.cancelled && (expectedMs === undefined || t.ms === expectedMs)) {
        t.cancelled = true;
        t.fn();
        return;
      }
    }
    throw new Error(`No active after timer (expectedMs=${expectedMs})`);
  }

  activeAfterTimers(): { ms: number; fn: () => void; cancelled: boolean }[] {
    return this.afterTimers.filter((t) => !t.cancelled);
  }

  checking(): boolean {
    return false;
  }
  now(): number {
    return this.nowMs;
  }
  settings(): Record<string, unknown> {
    return { font_size: 14, terminal_line_height: 1.0, zoom: 1.0 };
  }
  layout(): unknown {
    return {
      id: "root",
      children: [{ id: BLOCK_ID, size: { px: DEFAULT_EXPANDED_PX } }],
    };
  }
  updates(): { app: { version: string } } | null {
    return { app: { version: "0.1.21" } };
  }
  platform(): "macos" | "windows" | "linux" {
    return "macos";
  }
  focused(): FocusedPaneInfo | null {
    return this.currentFocused;
  }
  panes(): PaneSummary[] {
    return this.currentPanes;
  }
  agents(): AgentSummary[] {
    return this.currentAgents;
  }
  terminalRows(): TerminalRowsSnapshot | null {
    return { total: this.rows.length, rows: this.rows };
  }
  openOverlay(spec: OverlayWindowSpec): string {
    const id = `ov-${this.nextOverlayId++}`;
    this.openedOverlays.push({ id, spec });
    return id;
  }
  closeOverlay(id: string): void {
    this.closedOverlays.push(id);
  }
  shared(key: string): unknown {
    return this.sharedStore.get(key);
  }
  setShared(key: string, value: unknown): void {
    this.sharedStore.set(key, value);
  }
  viewportSize(): ViewportSize {
    return this.currentViewport;
  }
  windowVisible(): boolean {
    return true;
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
  }
  async exec(command: string, args?: string[]): Promise<HostExecResult> {
    this.execCalls.push({ command, args });
    return this.execHandler(command, args);
  }
  async connectWebSocket(): Promise<HostWebSocket> {
    const ws = new FakeWebSocket();
    this.lastWs = ws;
    return ws;
  }
  async nextCommand(): Promise<string> {
    return new Promise<string>(() => {});
  }
  spawn(task: () => Promise<void>): void {
    void task();
  }
  scheduleAfter(ms: number, fn: () => void): HostTimer {
    const entry = { ms, fn, cancelled: false };
    this.afterTimers.push(entry);
    return {
      cancel() {
        entry.cancelled = true;
      },
    };
  }
  scheduleEvery(ms: number, fn: () => void): HostTimer {
    const entry = { ms, fn, cancelled: false };
    this.everyTimers.push(entry);
    return {
      cancel() {
        entry.cancelled = true;
      },
    };
  }
  notifyRender(): void {}
}

const DEFAULT_BINS: InstallBins = {
  hostBin: "/Users/dev/.local/bin/herdr-coach",
  wslBin: null,
};

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 10; i++) {
    await Promise.resolve();
  }
}

async function bootWithStatus(
  host: FakeResilienceHost,
  health: "ready" | "warming" | "warning" | "error" = "ready",
  detail: string | null = null,
): Promise<CoachComposerController> {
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
      health,
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail,
      lookup_config: {
        settle_ms: LOOKUP_DEFAULT_SETTLE_MS,
        max_chars: 500,
        max_lines: 4,
        enable_non_agent_panes: true,
      },
    },
  });
  await flushMicrotasks();
  return controller;
}

describe("Failure isolation & WS self-healing (Seam 3: HerdrHost)", () => {
  it("maps all 4 failure classes to exact rail dot health, keeps Send Raw working, and sends bypass_cache:true on Retry", async () => {
    const host = new FakeResilienceHost();
    const controller = await bootWithStatus(host, "ready");

    // 1. setup_required on coach lane -> Red rail dot w/ 1-line fix, inline error, Send Raw works
    controller.onDraftChanged("please check auth");
    controller.handleEnter();
    await flushMicrotasks();
    let reqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId,
      error_class: "setup_required",
      message: "Missing API key for `deepseek`",
      hint: "Run `herdr-coach auth set deepseek --stdin`.",
      retryable: false,
    });
    await flushMicrotasks();

    let snap = controller.getSnapshot();
    assert.equal(snap.health, "error", "setup_required must flip rail dot Red");
    assert.match(snap.detail ?? "", /herdr-coach auth set deepseek/);
    assert.equal(snap.coachPhase, "error");
    assert.equal(snap.coachErrorClass, "setup_required");

    // Stale request.error with mismatched request_id must be ignored and never mutate rail dot
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail: null,
    });
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId + 9999,
      error_class: "auth_failed",
      message: "stale error",
      hint: "must ignore",
      retryable: false,
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "ready");

    // Retry explicitly sends bypass_cache: true
    controller.requestCoaching(true);
    await flushMicrotasks();
    const retryFrame = host.lastWs!.sentFrames().at(-1)!;
    assert.equal(retryFrame.type, "coach.request");
    assert.equal(retryFrame.bypass_cache, true);
    reqId = Number(retryFrame.request_id);

    // 2. auth_failed -> Red rail dot w/ 1-line fix; Send Raw still injects original draft!
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId,
      error_class: "auth_failed",
      message: "Authentication failed (HTTP 401)",
      hint: "Check DEEPSEEK_API_KEY and retry.",
      retryable: false,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(snap.health, "error", "auth_failed must flip rail dot Red");
    assert.match(snap.detail ?? "", /DEEPSEEK_API_KEY/);

    controller.handleSendRaw();
    assert.equal(host.clipboardWrites.at(-1), "please check auth");

    // 3. quota_or_rate_limited -> Amber rail dot; Send Raw still works
    controller.onDraftChanged("rewrite this message");
    controller.handleEnter();
    await flushMicrotasks();
    reqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId,
      error_class: "quota_or_rate_limited",
      message: "Rate limit exceeded (HTTP 429)",
      hint: "Wait briefly or switch Coach Backend.",
      retryable: false,
      cooldown_ms: 42_000,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(snap.health, "warning", "quota_or_rate_limited must flip rail dot Amber");
    assert.match(snap.detail ?? "", /switch Coach Backend/i);

    // 4. Successful manual retry restores rail dot back to Green (ready)
    controller.requestCoaching(true);
    await flushMicrotasks();
    reqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: reqId,
      status: "rewrite",
      preview_rewrite: "Rewrite this message cleanly.",
      final_rewrite: "Rewrite this message cleanly.",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 120, total: 240 },
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(snap.health, "ready", "successful retry must restore rail dot Green");
    assert.equal(snap.detail, null);

    // 5. Ordinary transient_or_process_error (local server not running) keeps rail dot Green!
    controller.onDraftChanged("check local ollama error");
    controller.handleEnter();
    await flushMicrotasks();
    reqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId,
      error_class: "transient_or_process_error",
      message: "Local server not running for `ollama` (http://127.0.0.1:11434/v1)",
      hint: "Start `ollama` locally or switch Coach Backend.",
      retryable: false,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(
      snap.health,
      "ready",
      "ordinary transient error must keep rail dot Green",
    );
    assert.match(snap.coachError ?? "", /local server not running/i);

    // 6. Circuit breaker open -> flips rail dot Red!
    controller.requestCoaching(true);
    await flushMicrotasks();
    reqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: reqId,
      error_class: "transient_or_process_error",
      message: "Antigravity ACP circuit breaker open after 3 crashes in 60s",
      hint: "Click Retry or switch Coach Backend.",
      retryable: true,
    });
    await flushMicrotasks();
    snap = controller.getSnapshot();
    assert.equal(
      snap.health,
      "error",
      "open circuit breaker must flip rail dot Red",
    );

    await controller.close();
  });

  it("shows warming hint on early Prompt Coaching and Selection Lookup requests during ACP warm-up", async () => {
    const host = new FakeResilienceHost();
    const controller = await bootWithStatus(
      host,
      "warming",
      "Warming up Coach Backend...",
    );

    // Early Prompt Coaching while health === warming
    controller.onDraftChanged("early draft during warmup");
    controller.handleEnter();
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "warming");
    assert.equal(controller.getSnapshot().coachPhase, "loading");

    // Early Selection Lookup while health === warming sets warming:true in shared state
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer(LOOKUP_DEFAULT_SETTLE_MS);
    await flushMicrotasks();

    const lookupState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(lookupState.phase, "loading");
    assert.equal(lookupState.warming, true);

    // Once daemon finishes warm-up -> clears warming flag on open card
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "antigravity",
      model: "gemini-helium",
      lookup_paused: false,
      badges: [],
      detail: null,
    });
    await flushMicrotasks();
    const afterWarm = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(afterWarm.warming, false);

    await controller.close();
  });

  it("suppresses Selection Lookup on setup_required/auth_failed with 1-time toast, enforces 5m / Retry-After cooldown across lanes, and auto-dismisses transient errors after ~3s", async () => {
    const host = new FakeResilienceHost();
    const controller = await bootWithStatus(host, "ready");

    const triggerLookup = async () => {
      controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
      const active = host.activeAfterTimers().find((t) => t.ms === LOOKUP_DEFAULT_SETTLE_MS);
      if (active) {
        host.fireLastAfterTimer(LOOKUP_DEFAULT_SETTLE_MS);
      }
      await flushMicrotasks();
    };

    // 1. setup_required on lookup lane -> Red rail dot + 1-time toast + automatic suppression
    await triggerLookup();
    assert.equal(host.openedOverlays.length, 1);
    let lookupReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;

    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: lookupReqId,
      error_class: "setup_required",
      message: "Antigravity CLI (`agy`) not found",
      hint: "Install `agy` or run `herdr-coach use <backend>`.",
      retryable: false,
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().health, "error", "lookup setup_required must flip rail Red");
    assert.equal(host.closedOverlays.length, 1);
    assert.equal(host.toasts.length, 1);

    // Subsequent selections are suppressed with zero extra toasts or overlays
    await triggerLookup();
    assert.equal(host.openedOverlays.length, 1);
    assert.equal(host.toasts.length, 1);

    // Healthy status restores lookup and re-arms toast debounce
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail: null,
    });
    await flushMicrotasks();

    // 2. quota_or_rate_limited triggered from COACH lane with Retry-After (45s) ->
    // Amber rail dot + Selection Lookup cooldown for 45s, cleared immediately on manual Retry success!
    controller.onDraftChanged("trigger quota on coach lane");
    controller.handleEnter();
    await flushMicrotasks();
    const coachReqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: coachReqId,
      error_class: "quota_or_rate_limited",
      message: "HTTP 429 Too Many Requests",
      hint: "Wait 45s or switch Coach Backend.",
      retryable: false,
      cooldown_ms: 45_000,
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "warning");

    // Within 45s -> Selection Lookup is suppressed
    host.nowMs += 30_000;
    const overlaysBefore = host.openedOverlays.length;
    await triggerLookup();
    assert.equal(
      host.openedOverlays.length,
      overlaysBefore,
      "coach-lane 429 must activate Selection Lookup cooldown",
    );

    // Successful manual Retry on Prompt Coaching clears cooldown IMMEDIATELY!
    controller.requestCoaching(true);
    await flushMicrotasks();
    const retryCoachReqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: retryCoachReqId,
      status: "natural",
      preview_rewrite: "",
      final_rewrite: "",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 90, total: 120 },
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "ready");

    await triggerLookup();
    assert.equal(
      host.openedOverlays.length,
      overlaysBefore + 1,
      "successful manual retry must immediately clear lookup quota cooldown",
    );

    // 3. Default 5-minute cooldown when lookup gets 429 without explicit cooldown_ms,
    //    suppressed at 4 min, cleared on backend switch!
    lookupReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: lookupReqId,
      error_class: "quota_or_rate_limited",
      message: "RESOURCE_EXHAUSTED",
      hint: "Switch Coach Backend.",
      retryable: false,
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "warning");

    host.nowMs += LOOKUP_QUOTA_COOLDOWN_MS - 60_000; // 4 minutes elapsed
    const overlaysDuring5m = host.openedOverlays.length;
    await triggerLookup();
    assert.equal(
      host.openedOverlays.length,
      overlaysDuring5m,
      "default 5-minute cooldown must still suppress at 4 minutes",
    );

    // Explicit backend switch clears cooldown immediately
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "ollama",
      model: "qwen3:4b",
      lookup_paused: false,
      badges: [],
      detail: null,
    });
    await flushMicrotasks();
    await triggerLookup();
    assert.equal(host.openedOverlays.length, overlaysDuring5m + 1);

    // 4. transient_or_process_error on lookup ("Local server not running") ->
    // inline error inside opened card, rail stays Green, auto-dismisses after ~3s without taking focus
    lookupReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: lookupReqId,
      error_class: "transient_or_process_error",
      message: "Local server not running for `ollama` (http://127.0.0.1:11434/v1)",
      hint: "Start `ollama` locally.",
      retryable: false,
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().health, "ready", "transient lookup error keeps rail Green");
    const errState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(errState.phase, "error");
    assert.match(errState.error ?? "", /local server not running/i);

    const closesBefore = host.closedOverlays.length;
    host.fireLastAfterTimer(LOOKUP_TRANSIENT_DISMISS_MS);
    assert.equal(host.closedOverlays.length, closesBefore + 1);

    await controller.close();
  });

  it("performs exactly 1 debounced ensure self-heal on unexpected WS drop before flagging rail Red", async () => {
    // Part A: Self-heal fails -> flags rail Red after 1 attempt, never retries a 2nd time automatically;
    // also unblocks any in-flight coach/lookup turn cleanly on drop.
    {
      const host = new FakeResilienceHost();
      const controller = await bootWithStatus(host, "ready");
      assert.equal(host.execCalls.length, 1);

      // Start an in-flight coaching request and an in-flight lookup request
      controller.onDraftChanged("draft in flight during ws drop");
      controller.handleEnter();
      controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
      host.fireLastAfterTimer(LOOKUP_DEFAULT_SETTLE_MS);
      await flushMicrotasks();
      assert.equal(controller.getSnapshot().coachPhase, "loading");

      // Next ensure attempt will fail
      host.execHandler = async () => ({
        code: 1,
        stdout: "",
        stderr: "failed to restart daemon",
      });

      // Unexpected WS drop -> rail shows warming (NOT red yet!), in-flight turns exit loading cleanly
      host.lastWs!.failRead(new Error("EOF"));
      await flushMicrotasks();

      let snap = controller.getSnapshot();
      assert.equal(
        snap.health,
        "warming",
        "unexpected drop must attempt 1 debounced self-heal before flagging rail Red",
      );
      assert.equal(
        snap.coachPhase,
        "error",
        "in-flight coaching turn must not hang forever on WS drop",
      );
      // Send Raw still works even while reconnecting!
      controller.handleSendRaw();
      assert.equal(host.clipboardWrites.at(-1), "draft in flight during ws drop");

      // Lookup card shows inline error and schedules ~3s auto-dismiss
      const droppedLookup = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
      assert.equal(droppedLookup.phase, "error");

      // Debounced self-heal timer fires ONCE -> calls exec(bin, ["ensure"]) -> fails -> rail Red!
      host.fireLastAfterTimer(400);
      await flushMicrotasks();
      assert.equal(host.execCalls.length, 2);
      assert.deepEqual(host.execCalls[1], {
        command: DEFAULT_BINS.hostBin,
        args: ["ensure"],
      });

      snap = controller.getSnapshot();
      assert.equal(snap.health, "error", "failed 1-shot self-heal must flag rail Red");
      assert.equal(
        host.activeAfterTimers().filter((t) => t.ms === 400).length,
        0,
        "must NOT schedule a second automatic self-heal after 1-shot failure",
      );

      // Manual reconnect re-arms and succeeds
      host.execHandler = async () => ({
        code: 0,
        stdout: JSON.stringify({
          port: 49301,
          token: "d".repeat(64),
          protocol_version: PROTOCOL_VERSION,
        }),
        stderr: "",
      });
      controller.triggerReconnect();
      await flushMicrotasks();
      assert.equal(host.execCalls.length, 3);

      await controller.close();
    }

    // Part B: Self-heal succeeds on ensure + WS connect, then drops BEFORE auth.ok ->
    // flags rail Red immediately without scheduling a 2nd ensure!
    {
      const host = new FakeResilienceHost();
      const controller = await bootWithStatus(host, "ready");
      assert.equal(host.execCalls.length, 1);

      // First drop -> 1 debounced self-heal
      host.lastWs!.failRead(new Error("connection reset"));
      await flushMicrotasks();
      assert.equal(controller.getSnapshot().health, "warming");

      host.fireLastAfterTimer(400);
      await flushMicrotasks();
      assert.equal(host.execCalls.length, 2);

      // New socket drops BEFORE auth.ok arrives -> must flag rail Red with NO 3rd ensure
      host.lastWs!.failRead(new Error("dropped before auth.ok"));
      await flushMicrotasks();
      assert.equal(controller.getSnapshot().health, "error");
      assert.equal(host.execCalls.length, 2);
      assert.equal(
        host.activeAfterTimers().filter((t) => t.ms === 400).length,
        0,
      );

      await controller.close();
    }
  });

  it("keeps quota cooldown and lookup suppression active on cached coach.done, clearing only on live completion", async () => {
    const host = new FakeResilienceHost();
    const controller = await bootWithStatus(host, "ready");

    const triggerLookup = async () => {
      controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
      const active = host.activeAfterTimers().find((t) => t.ms === LOOKUP_DEFAULT_SETTLE_MS);
      if (active) {
        host.fireLastAfterTimer(LOOKUP_DEFAULT_SETTLE_MS);
      }
      await flushMicrotasks();
    };

    // 1. Trigger quota cooldown on coach lane (45s Retry-After)
    controller.onDraftChanged("trigger quota cooldown");
    controller.handleEnter();
    await flushMicrotasks();
    const errReqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "coach",
      request_id: errReqId,
      error_class: "quota_or_rate_limited",
      message: "HTTP 429 Too Many Requests",
      hint: "Wait 45s or switch Coach Backend.",
      retryable: false,
      cooldown_ms: 45_000,
    });
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().health, "warning");

    // 2. Cached coach.done MUST NOT clear quota cooldown or restore health to ready
    controller.onDraftChanged("previously cached draft");
    controller.handleEnter();
    await flushMicrotasks();
    const cachedReqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: cachedReqId,
      status: "rewrite",
      preview_rewrite: "Previously cached draft.",
      final_rewrite: "Previously cached draft.",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: true,
      timing_ms: { ttft: 1, total: 1 },
    });
    await flushMicrotasks();

    assert.equal(
      controller.getSnapshot().health,
      "warning",
      "cached coach.done must not clear Amber quota warning",
    );
    const overlaysBefore = host.openedOverlays.length;
    await triggerLookup();
    assert.equal(
      host.openedOverlays.length,
      overlaysBefore,
      "cached coach.done must NOT clear active Selection Lookup quota cooldown",
    );

    // 3. Live manual retry (cached: false) DOES clear cooldown & restores ready health
    controller.requestCoaching(true);
    await flushMicrotasks();
    const liveReqId = Number(host.lastWs!.sentFrames().at(-1)!.request_id);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: liveReqId,
      status: "rewrite",
      preview_rewrite: "Live retried draft.",
      final_rewrite: "Live retried draft.",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 110, total: 210 },
    });
    await flushMicrotasks();

    assert.equal(controller.getSnapshot().health, "ready");
    await triggerLookup();
    assert.equal(
      host.openedOverlays.length,
      overlaysBefore + 1,
      "live coach.done (cached: false) must clear Selection Lookup quota cooldown",
    );

    await controller.close();
  });

  it("suppresses Selection Lookup with 1-time debounced toast on auth.error (protocol_mismatch and invalid_token) until healthy", async () => {
    for (const code of ["protocol_mismatch", "invalid_token"] as const) {
      const host = new FakeResilienceHost();
      const controller = new CoachComposerController(host, DEFAULT_BINS);
      controller.init();
      await flushMicrotasks();

      const triggerLookup = async () => {
        controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
        const active = host.activeAfterTimers().find((t) => t.ms === LOOKUP_DEFAULT_SETTLE_MS);
        if (active) {
          host.fireLastAfterTimer(LOOKUP_DEFAULT_SETTLE_MS);
        }
        await flushMicrotasks();
      };

      host.lastWs!.pushIncoming({
        type: "auth.error",
        code,
        message:
          code === "protocol_mismatch"
            ? "Protocol version mismatch; run herdr-coach sync"
            : "Invalid authentication token",
      });
      host.lastWs!.failRead(new Error("closed after auth.error"));
      await flushMicrotasks();

      assert.equal(controller.getSnapshot().health, "error");
      assert.equal(
        host.toasts.length,
        1,
        `auth.error(${code}) must emit 1-time debounced notifyToast`,
      );

      // Multiple selections must be suppressed with zero error overlays and zero extra toasts
      await triggerLookup();
      await triggerLookup();
      assert.equal(
        host.openedOverlays.length,
        0,
        `auth.error(${code}) must suppress Selection Lookup auto-popup`,
      );
      assert.equal(
        host.toasts.length,
        1,
        `auth.error(${code}) toast must stay debounced to 1`,
      );

      // Reconnecting cleanly with healthy ready status restores Selection Lookup
      await controller.bootDaemon();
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
          lookup_config: {
            settle_ms: LOOKUP_DEFAULT_SETTLE_MS,
            max_chars: 500,
            max_lines: 4,
            enable_non_agent_panes: true,
          },
        },
      });
      await flushMicrotasks();

      await triggerLookup();
      assert.equal(
        host.openedOverlays.length,
        1,
        `Selection Lookup must resume after healthy auth.ok following ${code}`,
      );

      await controller.close();
    }
  });
});
