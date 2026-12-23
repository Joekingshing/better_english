import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BLOCK_ID,
  DEFAULT_EXPANDED_PX,
  LOOKUP_DEFAULT_SETTLE_MS,
  LOOKUP_MAX_H,
  LOOKUP_MAX_W,
  LOOKUP_POLL_MS,
  LOOKUP_QUOTA_COOLDOWN_MS,
  LOOKUP_TRANSIENT_DISMISS_MS,
  PROTOCOL_VERSION,
  RAIL_PX,
  SHARED_LOOKUP_DISMISS,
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

export function makeRow(text: string, wrapped = false, padTo = 0): TerminalRow {
  const cells: { text: string; wide: boolean }[] = [];
  for (const ch of text) {
    const code = ch.codePointAt(0) ?? 0;
    const wide = code >= 0x4e00 && code <= 0x9fff;
    cells.push({ text: ch, wide });
  }
  let col = cells.reduce((acc, c) => acc + (c.wide ? 2 : 1), 0);
  while (col < padTo) {
    cells.push({ text: "", wide: false });
    col++;
  }
  return { cells, wrapped };
}

class FakeLookupHerdrHost implements HerdrHost {
  isChecking = false;
  nowMs = 1_000_000;
  currentSettings: Record<string, unknown> = {
    font_size: 14,
    terminal_line_height: 1.0,
    zoom: 1.0,
  };
  currentLayout: unknown = {
    id: "root",
    children: [{ id: BLOCK_ID, size: { px: DEFAULT_EXPANDED_PX } }],
  };
  currentUpdates: { app: { version: string } } | null = {
    app: { version: "0.1.21" },
  };
  currentPlatform: "macos" | "windows" | "linux" = "macos";
  currentViewport: ViewportSize = { width: 1280, height: 800 };
  isWindowVisible = true;

  currentFocused: FocusedPaneInfo | null = {
    space: "space-1",
    tab: "tab-1",
    pane: "pane-1",
    terminal: "term-1",
    selection: null,
  };
  currentPanes: PaneSummary[] = [
    {
      pane: "pane-1",
      terminal: "term-1",
      title: "Antigravity CLI",
      name: null,
      app: "agy",
      program: { key: "agy", name: "Antigravity", agent: true },
      scroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
    },
  ];
  currentAgents: AgentSummary[] = [
    { address: "term-1", pane: "pane-1", app: "agy" },
  ];
  terminalBuffers = new Map<string, TerminalRow[]>();

  clipboardReads = 0;
  clipboardWrites: string[] = [];
  readonly toasts: ToastNotification[] = [];
  readonly ranCommands: { name: string; args?: Record<string, unknown> }[] = [];
  readonly openedOverlays: { id: string; spec: OverlayWindowSpec }[] = [];
  readonly closedOverlays: string[] = [];
  readonly sharedStore = new Map<string, unknown>();
  readonly afterTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];
  readonly everyTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];

  private nextOverlayId = 1;
  private pendingCommands: string[] = [];
  private commandWaiter: ((cmd: string) => void) | null = null;
  lastWs: FakeWebSocket | null = null;

  setTerminalRows(terminal: string, rows: TerminalRow[]): void {
    this.terminalBuffers.set(terminal, rows);
  }

  emitCommand(cmd: string): void {
    if (this.commandWaiter) {
      const resolve = this.commandWaiter;
      this.commandWaiter = null;
      resolve(cmd);
    } else {
      this.pendingCommands.push(cmd);
    }
  }

  fireLastAfterTimer(): void {
    for (let i = this.afterTimers.length - 1; i >= 0; i--) {
      const t = this.afterTimers[i];
      if (!t.cancelled) {
        t.cancelled = true;
        t.fn();
        return;
      }
    }
    throw new Error("No active after timer to fire");
  }

  tickEveryTimers(): void {
    for (const t of [...this.everyTimers]) {
      if (!t.cancelled) {
        t.fn();
      }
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
  agents(): AgentSummary[] {
    return this.currentAgents;
  }
  terminalRows(
    terminal: string,
    from: number,
    count: number,
  ): TerminalRowsSnapshot | null {
    const buf = this.terminalBuffers.get(terminal);
    if (!buf) return null;
    const clampedCount = Math.min(128, Math.max(0, count));
    const slice = buf.slice(from, from + clampedCount);
    return { total: buf.length, rows: slice };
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
    return this.isWindowVisible;
  }
  readClipboard(): string | undefined {
    this.clipboardReads++;
    return "untouched clipboard";
  }
  writeClipboard(text: string): void {
    this.clipboardWrites.push(text);
  }
  notifyToast(n: ToastNotification): void {
    this.toasts.push(n);
  }
  run(name: string, args?: Record<string, unknown>): void {
    this.ranCommands.push({ name, args });
  }
  async exec(): Promise<HostExecResult> {
    return {
      code: 0,
      stdout: JSON.stringify({
        port: 49200,
        token: "b".repeat(64),
        protocol_version: PROTOCOL_VERSION,
      }),
      stderr: "",
    };
  }
  async connectWebSocket(): Promise<HostWebSocket> {
    const ws = new FakeWebSocket();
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
  notifyRender(): void {
    // no-op in headless test
  }
}

const DEFAULT_BINS: InstallBins = {
  hostBin: "/usr/local/bin/herdr-coach",
  wslBin: null,
};

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 8; i++) {
    await Promise.resolve();
  }
}

async function bootAuthed(
  host: FakeLookupHerdrHost,
  lookupConfig?: {
    settle_ms: number;
    max_chars: number;
    max_lines: number;
    enable_non_agent_panes: boolean;
  },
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
      health: "ready",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail: null,
      lookup_config: lookupConfig ?? {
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

describe("Selection Lookup (Seam 3: HerdrHost)", () => {
  it("extracts soft-wrapped terminalRows selection and ~6-row/600-char context without touching clipboard", async () => {
    const host = new FakeLookupHerdrHost();
    const longBefore = "Before context sentence that repeats to test the 600 char cap. ".repeat(
      12,
    );
    const longAfter = "After context sentence that repeats to test the 600 char cap. ".repeat(
      12,
    );
    host.setTerminalRows("term-1", [
      makeRow(longBefore.slice(0, 140), true),
      makeRow(longBefore.slice(140, 280), true),
      makeRow(longBefore.slice(280, 420), true),
      makeRow(longBefore.slice(420, 560), true),
      makeRow(longBefore.slice(560, 700), false),
      makeRow("Please verify the recon", true),
      makeRow("nection backoff ", true, 24),
      makeRow("window carefully.", false),
      makeRow(longAfter.slice(0, 140), true),
      makeRow(longAfter.slice(140, 280), true),
      makeRow(longAfter.slice(280, 420), true),
      makeRow(longAfter.slice(420, 560), true),
      makeRow(longAfter.slice(560, 700), false),
    ]);

    // Backward drag from row 7 col 5 back to row 5 col 18 ("reconnection backoff window")
    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-1",
      terminal: "term-1",
      selection: {
        start: { row: 7, col: 5 },
        end: { row: 5, col: 18 },
      },
    };

    const controller = await bootAuthed(host);
    controller.onWindowMouseUp({ position: { x: 240, y: 180 }, clickCount: 1 });
    assert.equal(host.afterTimers[host.afterTimers.length - 1].ms, 250);

    host.fireLastAfterTimer();
    await flushMicrotasks();

    // Zero clipboard interaction
    assert.equal(host.clipboardReads, 0);
    assert.equal(host.clipboardWrites.length, 0);

    const lookupReqs = host
      .lastWs!.sentFrames()
      .filter((f) => f.type === "lookup.request");
    assert.equal(lookupReqs.length, 1);
    assert.equal(lookupReqs[0].selection, "reconnection backoff window");
    const ctxBefore = String(lookupReqs[0].context_before);
    const ctxAfter = String(lookupReqs[0].context_after);
    assert.ok(ctxBefore.endsWith("Please verify the"));
    assert.ok(ctxBefore.length <= 600, `context_before exceeded 600: ${ctxBefore.length}`);
    assert.ok(ctxAfter.startsWith("carefully."));
    assert.ok(ctxAfter.length <= 600, `context_after exceeded 600: ${ctxAfter.length}`);

    const sharedState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(sharedState.selection, "reconnection backoff window");
    assert.equal(sharedState.phase, "loading");

    await controller.close();
  });

  it("silently skips select-all, >500 chars, >4 lines, non-English/hex, URLs/paths, non-agent panes, paused state, and coach UI selections", async () => {
    const host = new FakeLookupHerdrHost();
    const controller = await bootAuthed(host);

    const triggerWith = async (
      rows: TerminalRow[],
      selection: { start: { row: number; col: number }; end: { row: number; col: number } },
      pos = { x: 200, y: 150 },
    ) => {
      host.setTerminalRows("term-1", rows);
      host.currentFocused = {
        space: "space-1",
        tab: "tab-1",
        pane: "pane-1",
        terminal: "term-1",
        selection,
      };
      controller.onWindowMouseUp({ position: pos, clickCount: 1 });
      if (host.afterTimers.some((t) => !t.cancelled)) {
        host.fireLastAfterTimer();
      }
      await flushMicrotasks();
    };

    // 1. Select-all spanning terminal buffer
    await triggerWith(
      Array.from({ length: 10 }, (_, i) => makeRow(`Line ${i} english text`)),
      { start: { row: 0, col: 0 }, end: { row: 9, col: 19 } },
    );

    // 2. > 500 chars
    await triggerWith(
      [makeRow("english ".repeat(70), false)],
      { start: { row: 0, col: 0 }, end: { row: 0, col: 559 } },
    );

    // 3. > 4 logical lines
    await triggerWith(
      [
        makeRow("first line"),
        makeRow("second line"),
        makeRow("third line"),
        makeRow("fourth line"),
        makeRow("fifth line"),
      ],
      { start: { row: 0, col: 0 }, end: { row: 4, col: 9 } },
    );

    // 4. No English word (pure numbers, punctuation, CJK-only, hex hash)
    await triggerWith([makeRow("1234567890")], { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } });
    await triggerWith([makeRow("中文内容测试")], { start: { row: 0, col: 0 }, end: { row: 0, col: 11 } });
    await triggerWith([makeRow("9b65903a5c25")], { start: { row: 0, col: 0 }, end: { row: 0, col: 11 } });

    // 5. URL and path-like tokens without spaces
    await triggerWith([makeRow("https://example.com/docs/api")], {
      start: { row: 0, col: 0 },
      end: { row: 0, col: 27 },
    });
    await triggerWith([makeRow("src/engine/lookup.rs")], {
      start: { row: 0, col: 0 },
      end: { row: 0, col: 19 },
    });
    await triggerWith([makeRow("C:\\Users\\dev\\herdr-coach.exe")], {
      start: { row: 0, col: 0 },
      end: { row: 0, col: 27 },
    });

    // 6. Mouse-up inside coach-composer bottom block (y >= 800 - 216 = 584)
    await triggerWith(
      [makeRow("idempotent")],
      { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
      { x: 200, y: 650 },
    );

    // 7. Composer textarea focused
    controller.setInputFocused(true);
    await triggerWith([makeRow("idempotent")], {
      start: { row: 0, col: 0 },
      end: { row: 0, col: 9 },
    });
    controller.setInputFocused(false);

    // 8. Paused state
    controller.toggleLookupPaused();
    await triggerWith([makeRow("idempotent")], {
      start: { row: 0, col: 0 },
      end: { row: 0, col: 9 },
    });
    controller.toggleLookupPaused();

    // 9. Non-agent pane when enable_non_agent_panes = false
    host.lastWs!.pushIncoming({
      type: "status.update",
      health: "ready",
      backend: "deepseek",
      model: "deepseek-flash",
      lookup_paused: false,
      badges: [],
      detail: null,
      lookup_config: {
        settle_ms: 250,
        max_chars: 500,
        max_lines: 4,
        enable_non_agent_panes: false,
      },
    });
    await flushMicrotasks();
    host.currentPanes = [
      {
        pane: "pane-shell",
        terminal: "term-shell",
        title: "zsh",
        name: null,
        app: null,
        program: { key: "shell", name: "zsh", agent: false },
        scroll: { total: 10, offset: 0, len: 10, from_bottom: 0 },
      },
    ];
    host.currentAgents = [];
    host.setTerminalRows("term-shell", [makeRow("idempotent")]);
    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-shell",
      terminal: "term-shell",
      selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
    };
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    if (host.afterTimers.some((t) => !t.cancelled)) {
      host.fireLastAfterTimer();
    }
    await flushMicrotasks();

    const lookupReqs = host
      .lastWs!.sentFrames()
      .filter((f) => f.type === "lookup.request");
    assert.equal(lookupReqs.length, 0, "all skipped selections must emit zero backend calls");
    assert.equal(host.openedOverlays.length, 0, "all skipped selections must open zero overlays");

    await controller.close();
  });

  it("resets configurable settle_ms on double/triple-click, anchors below or Flip-Above Strategy A without key, and closes prior overlay first", async () => {
    const host = new FakeLookupHerdrHost();
    host.currentViewport = { width: 1280, height: 800 };
    host.setTerminalRows("term-1", [
      makeRow("idempotent retries are safe"),
      makeRow("near the bottom edge of viewport"),
    ]);

    const controller = await bootAuthed(host, {
      settle_ms: 350,
      max_chars: 500,
      max_lines: 4,
      enable_non_agent_panes: true,
    });

    // Double-click / Shift+click extend resets the 350ms settle timer
    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-1",
      terminal: "term-1",
      selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
    };
    controller.onWindowMouseUp({ position: { x: 1180, y: 200 }, clickCount: 1 });
    const firstTimer = host.afterTimers[host.afterTimers.length - 1];
    assert.equal(firstTimer.ms, 350);

    // Second mouse-up extends selection before settle fires
    host.currentFocused = {
      ...host.currentFocused,
      selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 17 } },
    };
    controller.onWindowMouseUp({ position: { x: 1180, y: 200 }, clickCount: 2 });
    assert.equal(firstTimer.cancelled, true, "prior settle timer must cancel on click extend");

    host.fireLastAfterTimer();
    await flushMicrotasks();

    assert.equal(host.openedOverlays.length, 1);
    const below = host.openedOverlays[0];
    assert.equal(below.spec.mod, "coach-lookup");
    assert.equal(below.spec.kind, "window");
    assert.equal(below.spec.frame, "none");
    assert.equal(below.spec.width, LOOKUP_MAX_W);
    assert.equal(below.spec.height, undefined, "below placement omits fixed height");
    assert.equal("key" in below.spec, false, "must omit key for fresh anchoring");
    assert.equal(below.spec.at.x, 1280 - LOOKUP_MAX_W - 8, "x clamped inside right margin");
    assert.ok(below.spec.at.y > 200 && below.spec.at.y < 240);
    const belowState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(belowState.flipped, false);
    assert.equal(belowState.selection, "idempotent retries");

    // Collapse composer to 34px rail and select near bottom edge -> Flip-Above Strategy A
    host.currentLayout = {
      id: "root",
      children: [{ id: BLOCK_ID, size: { px: RAIL_PX } }],
    };
    controller.onBlockResized(1280, RAIL_PX);

    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-1",
      terminal: "term-1",
      selection: { start: { row: 1, col: 9 }, end: { row: 1, col: 19 } },
    };
    controller.onWindowMouseUp({ position: { x: 300, y: 710 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();

    // Must close prior overlay and cancel prior in-flight lookup before reopening
    assert.deepEqual(host.closedOverlays, [below.id]);
    const cancels = host
      .lastWs!.sentFrames()
      .filter((f) => f.type === "request.cancel" && f.lane === "lookup");
    assert.equal(cancels.length, 1);
    assert.equal(cancels[0].request_id, belowState.requestId);

    assert.equal(host.openedOverlays.length, 2);
    const above = host.openedOverlays[1];
    assert.equal(above.spec.mod, "coach-lookup");
    assert.equal(above.spec.kind, "window");
    assert.equal(above.spec.frame, "none");
    assert.equal(above.spec.width, LOOKUP_MAX_W);
    assert.equal(above.spec.height, LOOKUP_MAX_H, "Flip-Above Strategy A passes fixed 240px height");
    assert.equal("key" in above.spec, false, "Flip-Above must also omit key");
    assert.ok(
      above.spec.at.y < 710 - LOOKUP_MAX_H,
      `Flip-Above y (${above.spec.at.y}) must place bottom of 240px box above selection`,
    );
    const aboveState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(aboveState.flipped, true);
    assert.equal(aboveState.boxHeight, LOOKUP_MAX_H);

    await controller.close();
  });

  it("streams lookup.meta/text_delta/gloss/done into SHARED_LOOKUP_STATE and drops stale request_id frames", async () => {
    const host = new FakeLookupHerdrHost();
    host.setTerminalRows("term-1", [
      makeRow("The request was aborted due to backoff window."),
    ]);
    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-1",
      terminal: "term-1",
      selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 45 } },
    };

    const controller = await bootAuthed(host);
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();

    const activeReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;

    // Stale frame from another request_id must be ignored
    host.lastWs!.pushIncoming({
      type: "lookup.meta",
      request_id: activeReqId + 999,
      kind: "word",
      headword: "stale",
      ipa: "/steɪl/",
      pos: "adj.",
    });
    await flushMicrotasks();
    assert.equal(
      (host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState).phase,
      "loading",
    );

    // Real streaming sequence
    host.lastWs!.pushIncoming({
      type: "lookup.meta",
      request_id: activeReqId,
      kind: "sentence",
      headword: "",
      ipa: "",
      pos: "",
    });
    host.lastWs!.pushIncoming({
      type: "lookup.text_delta",
      request_id: activeReqId,
      field: "meaning",
      delta: "请求因退避窗口",
    });
    host.lastWs!.pushIncoming({
      type: "lookup.text_delta",
      request_id: activeReqId,
      field: "meaning",
      delta: "超时而中止。",
    });
    host.lastWs!.pushIncoming({
      type: "lookup.gloss",
      request_id: activeReqId,
      en: "backoff window",
      zh: "退避窗口",
    });
    await flushMicrotasks();

    const mid = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(mid.phase, "streaming");
    assert.equal(mid.kind, "sentence");
    assert.equal(mid.meaning, "请求因退避窗口超时而中止。");
    assert.deepEqual(mid.glosses, [{ en: "backoff window", zh: "退避窗口" }]);

    host.lastWs!.pushIncoming({
      type: "lookup.done",
      request_id: activeReqId,
      kind: "sentence",
      headword: "",
      ipa: "",
      pos: "",
      meaning: "请求因退避窗口超时而中止。",
      note: "",
      glosses: [{ en: "backoff window", zh: "退避窗口" }],
      cached: false,
      timing_ms: { ttft: 420, total: 950 },
    });
    await flushMicrotasks();

    const done = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(done.phase, "done");
    assert.equal(done.error, null);
    assert.equal(done.glosses.length, 1);

    await controller.close();
  });

  it("dismisses via 100ms poll timer and sends request.cancel on close button, selection clear/change, pane/tab switch, scroll, alt-screen toggle, and row shift", async () => {
    const scenarios: {
      name: string;
      initialScroll: { total: number; offset: number; len: number; from_bottom: number } | null;
      mutate: (host: FakeLookupHerdrHost) => void;
    }[] = [
      {
        name: "close button (SHARED_LOOKUP_DISMISS)",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          const prev = Number(h.sharedStore.get(SHARED_LOOKUP_DISMISS) ?? 0);
          h.sharedStore.set(SHARED_LOOKUP_DISMISS, prev + 1);
        },
      },
      {
        name: "selection cleared",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          h.currentFocused = { ...h.currentFocused!, selection: null };
        },
      },
      {
        name: "selection mutated",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          h.currentFocused = {
            ...h.currentFocused!,
            selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 4 } },
          };
        },
      },
      {
        name: "pane/tab/space switch",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          h.currentFocused = { ...h.currentFocused!, tab: "tab-2" };
        },
      },
      {
        name: "scroll offset moved",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          h.currentPanes[0] = {
            ...h.currentPanes[0],
            scroll: { total: 42, offset: 2, len: 40, from_bottom: 0 },
          };
        },
      },
      {
        name: "alt-screen toggle",
        initialScroll: { total: 40, offset: 0, len: 40, from_bottom: 0 },
        mutate: (h) => {
          h.currentPanes[0] = { ...h.currentPanes[0], scroll: null };
        },
      },
      {
        name: "alt-screen underlying row text shifted",
        initialScroll: null,
        mutate: (h) => {
          h.setTerminalRows("term-1", [makeRow("completely different output line")]);
        },
      },
    ];

    for (const sc of scenarios) {
      const host = new FakeLookupHerdrHost();
      host.currentPanes[0].scroll = sc.initialScroll;
      host.setTerminalRows("term-1", [makeRow("idempotent retry semantics")]);
      host.currentFocused = {
        space: "space-1",
        tab: "tab-1",
        pane: "pane-1",
        terminal: "term-1",
        selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
      };

      const controller = await bootAuthed(host);
      controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
      host.fireLastAfterTimer();
      await flushMicrotasks();

      assert.equal(host.openedOverlays.length, 1, sc.name);
      const poll = host.everyTimers[host.everyTimers.length - 1];
      assert.equal(poll.ms, LOOKUP_POLL_MS, sc.name);
      const reqId = (
        host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
      ).requestId;

      // Invisible window must NOT dismiss on tick
      host.isWindowVisible = false;
      host.tickEveryTimers();
      assert.equal(host.closedOverlays.length, 0, `${sc.name}: hidden window should skip poll`);
      host.isWindowVisible = true;

      // Healthy tick keeps overlay open
      host.tickEveryTimers();
      assert.equal(host.closedOverlays.length, 0, `${sc.name}: steady state stays open`);

      // Mutate condition and tick 100ms poll
      sc.mutate(host);
      host.tickEveryTimers();
      await flushMicrotasks();

      assert.deepEqual(
        host.closedOverlays,
        [host.openedOverlays[0].id],
        `${sc.name}: must close overlay`,
      );
      assert.equal(poll.cancelled, true, `${sc.name}: must stop poll timer`);
      const cancels = host
        .lastWs!.sentFrames()
        .filter(
          (f) =>
            f.type === "request.cancel" &&
            f.lane === "lookup" &&
            f.request_id === reqId,
        );
      assert.equal(cancels.length, 1, `${sc.name}: must send request.cancel`);

      if (sc.name.startsWith("close button")) {
        // Clicking × leaves terminal selection intact; a trailing mouse-up must NOT reopen the dismissed selection.
        controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
        if (host.afterTimers.some((t) => !t.cancelled)) {
          host.fireLastAfterTimer();
        }
        await flushMicrotasks();
        assert.equal(
          host.openedOverlays.length,
          1,
          "dismissing via × must not reopen for the same unchanged selection",
        );
      }

      await controller.close();
    }
  });

  it("pauses/resumes via Command Palette coach-composer.toggle-lookup, syncs state.update, and isolates all 4 error classes", async () => {
    const host = new FakeLookupHerdrHost();
    host.setTerminalRows("term-1", [makeRow("idempotent behavior")]);
    host.currentFocused = {
      space: "space-1",
      tab: "tab-1",
      pane: "pane-1",
      terminal: "term-1",
      selection: { start: { row: 0, col: 0 }, end: { row: 0, col: 9 } },
    };

    const controller = await bootAuthed(host);

    // 1. Open lookup, then trigger palette toggle-lookup -> closes card + sends state.update
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    assert.equal(host.openedOverlays.length, 1);

    host.emitCommand("toggle-lookup");
    await flushMicrotasks();
    assert.equal(host.closedOverlays.length, 1);
    assert.equal(controller.getSnapshot().lookupPaused, true);
    assert.ok(
      host
        .lastWs!.sentFrames()
        .some((f) => f.type === "state.update" && f.lookup_paused === true),
    );

    // Resume via toggle-lookup
    host.emitCommand("toggle-lookup");
    await flushMicrotasks();
    assert.equal(controller.getSnapshot().lookupPaused, false);

    // 2. transient_or_process_error -> inline error inside card + 3s auto-dismiss
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    const transientReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;

    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: transientReqId,
      error_class: "transient_or_process_error",
      message: "Local server not running",
      hint: "Start ollama locally.",
      retryable: false,
    });
    await flushMicrotasks();

    const errState = host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState;
    assert.equal(errState.phase, "error");
    assert.equal(errState.error, "Local server not running");
    const autoDismissTimer = host.afterTimers[host.afterTimers.length - 1];
    assert.equal(autoDismissTimer.ms, LOOKUP_TRANSIENT_DISMISS_MS);
    host.fireLastAfterTimer();
    assert.equal(host.closedOverlays.length, 2);

    // 3. auth_failed -> close card, one-time toast, suppress until status healthy
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    const authReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;

    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: authReqId,
      error_class: "auth_failed",
      message: "HTTP 401 Unauthorized",
      hint: "Run herdr-coach auth set deepseek",
      retryable: false,
    });
    await flushMicrotasks();
    assert.equal(host.closedOverlays.length, 3);
    assert.equal(host.toasts.length, 1);

    // Subsequent selection is silently suppressed
    const overlaysBeforeSuppressed = host.openedOverlays.length;
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    assert.equal(host.openedOverlays.length, overlaysBeforeSuppressed);
    assert.equal(host.toasts.length, 1, "must not spam toasts while suppressed");

    // Backend healthy status clears suppression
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

    // 4. quota_or_rate_limited -> 5-minute cooldown, cleared on backend switch
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    const quotaReqId = (
      host.sharedStore.get(SHARED_LOOKUP_STATE) as LookupSharedState
    ).requestId;

    host.lastWs!.pushIncoming({
      type: "request.error",
      lane: "lookup",
      request_id: quotaReqId,
      error_class: "quota_or_rate_limited",
      message: "HTTP 429",
      hint: "Wait or switch backend.",
      retryable: false,
      cooldown_ms: LOOKUP_QUOTA_COOLDOWN_MS,
    });
    await flushMicrotasks();

    // Within 5-minute cooldown -> silently skipped
    host.nowMs += 60_000;
    const overlaysBeforeCooldown = host.openedOverlays.length;
    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    assert.equal(host.openedOverlays.length, overlaysBeforeCooldown);

    // Switching backend clears cooldown immediately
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

    controller.onWindowMouseUp({ position: { x: 200, y: 150 }, clickCount: 1 });
    host.fireLastAfterTimer();
    await flushMicrotasks();
    assert.equal(host.openedOverlays.length, overlaysBeforeCooldown + 1);

    await controller.close();
  });
});
