import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BLOCK_ID,
  CLIPBOARD_RESTORE_MS,
  DEFAULT_EXPANDED_PX,
  FOCUS_HANDOFF_MS,
  PASTE_GAP_MS,
  PROTOCOL_VERSION,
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
import { CoachComposerController } from "./controller";
import {
  formatTokenWarningBanner,
  parsePreviewLines,
} from "./protection";

class FakeWebSocket implements HostWebSocket {
  readonly sent: string[] = [];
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
    if (this.waiter) {
      const resolve = this.waiter;
      this.waiter = null;
      resolve(new Error("socket closed"));
    } else {
      this.queue.push(new Error("socket closed"));
    }
  }
}

class FakeHerdrHost implements HerdrHost {
  nowMs = 2_000_000;
  currentLayout: unknown = {
    id: "root",
    children: [{ id: BLOCK_ID, size: { px: DEFAULT_EXPANDED_PX } }],
  };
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
  clipboardValue: string | undefined = "saved clipboard";
  readonly clipboardWrites: string[] = [];
  readonly ranCommands: { name: string; args?: Record<string, unknown> }[] = [];
  readonly scheduledTimers: { ms: number; fn: () => void; cancelled: boolean }[] = [];
  lastWs: FakeWebSocket | null = null;

  checking(): boolean {
    return false;
  }
  now(): number {
    return this.nowMs;
  }
  settings(): Record<string, unknown> {
    return {};
  }
  layout(): unknown {
    return this.currentLayout;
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
  readClipboard(): string | undefined {
    return this.clipboardValue;
  }
  writeClipboard(text: string): void {
    this.clipboardValue = text;
    this.clipboardWrites.push(text);
  }
  notifyToast(_n: ToastNotification): void {}
  run(name: string, args?: Record<string, unknown>): void {
    this.ranCommands.push({ name, args });
  }
  async exec(_command: string, _args?: string[]): Promise<HostExecResult> {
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
  async connectWebSocket(_url: string): Promise<HostWebSocket> {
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
    this.scheduledTimers.push(entry);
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
      backend: "ollama",
      model: "qwen3:4b",
      lookup_paused: false,
      badges: [],
      detail: null,
    },
  });
  await flushMicrotasks();
}

describe("Prompt Coaching non-prose protection (Seam 3: HerdrHost)", () => {
  it("immediately sends Tier-1 passthrough drafts on Enter and appends trailing space for bare /cmd", async () => {
    const host = new FakeHerdrHost();
    let inputVal = "";
    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onSetInputValue: (v) => {
        inputVal = v;
      },
    });
    await bootAuthenticated(host, controller);

    // 1. Bare /slash command: Enter -> daemon returns passthrough -> immediate send with trailing space
    controller.onDraftChanged("/compact");
    controller.handleEnter();
    await flushMicrotasks();

    const req1 = JSON.parse(host.lastWs!.sent.at(-1)!);
    assert.equal(req1.type, "coach.request");
    assert.equal(req1.draft, "/compact");

    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: req1.request_id,
      status: "passthrough",
    });
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: req1.request_id,
      status: "passthrough",
      preview_rewrite: "",
      final_rewrite: "/compact",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 0, total: 0 },
    });
    await flushMicrotasks();

    // Must inject immediately WITHOUT waiting for a second Enter, with trailing space guard applied!
    assert.equal(host.clipboardWrites[0], "/compact ");
    assert.equal(inputVal, "");
    assert.equal(controller.getSnapshot().coachPhase, "idle");

    // Complete injection sequence timers
    const tFocus = host.scheduledTimers.at(-1)!;
    assert.equal(tFocus.ms, FOCUS_HANDOFF_MS);
    tFocus.fn();
    const tGap = host.scheduledTimers.at(-1)!;
    assert.equal(tGap.ms, PASTE_GAP_MS);
    tGap.fn();
    assert.deepEqual(host.ranCommands.at(-1), {
      name: "terminal.send_key",
      args: { keys: "enter", terminal: "term-1" },
    });
    const tRestore = host.scheduledTimers.at(-1)!;
    assert.equal(tRestore.ms, CLIPBOARD_RESTORE_MS);
    tRestore.fn();
    assert.equal(host.clipboardWrites.at(-1), "saved clipboard");

    // 2. Shell command `!git status` passthrough injects verbatim with NO extra trailing space
    controller.onDraftChanged("!git status");
    controller.handleEnter();
    await flushMicrotasks();
    const req2 = JSON.parse(host.lastWs!.sent.at(-1)!);
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: req2.request_id,
      status: "passthrough",
    });
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: req2.request_id,
      status: "passthrough",
      preview_rewrite: "",
      final_rewrite: "!git status",
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 0, total: 0 },
    });
    await flushMicrotasks();
    assert.equal(host.clipboardWrites.at(-1), "!git status");

    await controller.close();
  });

  it("applies trailing-space completion-popup guard on @token and bare /cmd without touching punctuation or prose", async () => {
    const host = new FakeHerdrHost();
    const controller = new CoachComposerController(host, DEFAULT_BINS);
    await bootAuthenticated(host, controller);

    const guardedCases: [string, string][] = [
      ["Please inspect @src/engine/mod.rs", "Please inspect @src/engine/mod.rs "],
      ["Ask @verifier", "Ask @verifier "],
      ["Check @docs/spec/", "Check @docs/spec/ "],
      ["@agent-1", "@agent-1 "],
      ["/plan", "/plan "],
      ["/mcp:reload", "/mcp:reload "],
      ["Please run /compact", "Please run /compact "],
      // Negative cases: MUST remain untouched
      ["Please inspect @src/engine/mod.rs ", "Please inspect @src/engine/mod.rs "],
      ["Please inspect @src/engine/mod.rs\n", "Please inspect @src/engine/mod.rs\n"],
      ["Please inspect @src/engine/mod.rs.", "Please inspect @src/engine/mod.rs."],
      ["Please inspect @src/engine/mod.rs?", "Please inspect @src/engine/mod.rs?"],
      ["Please inspect @src/engine/mod.rs!", "Please inspect @src/engine/mod.rs!"],
      ["Please inspect (@src/engine/mod.rs)", "Please inspect (@src/engine/mod.rs)"],
      ["Run /compact.", "Run /compact."],
      ["Email alice@example.com", "Email alice@example.com"],
      ["See https://example.com/docs", "See https://example.com/docs"],
      ["Open /usr/local/bin/agy", "Open /usr/local/bin/agy"],
      ["/plan fix auth", "/plan fix auth"],
      ["Refactor the reconnect handler", "Refactor the reconnect handler"],
    ];

    for (const [input, expected] of guardedCases) {
      controller.onDraftChanged(input);
      controller.handleSendRaw();
      assert.equal(
        host.clipboardWrites.at(-1),
        expected,
        `trailing-space guard mismatch for ${JSON.stringify(input)}`,
      );
    }

    // Also verify guard applies on Accept & Send (Double-Enter) for a coached rewrite ending in @file
    controller.onDraftChanged("请检查 @src/engine/mod.rs");
    controller.handleEnter();
    await flushMicrotasks();
    const req = JSON.parse(host.lastWs!.sent.at(-1)!);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: req.request_id,
      status: "rewrite",
      preview_rewrite: "Please check @src/engine/mod.rs",
      final_rewrite: "Please check @src/engine/mod.rs",
      rewrite_segments: [{ text: "Please check @src/engine/mod.rs", changed: false }],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 100, total: 200 },
    });
    await flushMicrotasks();

    controller.handleEnter();
    host.nowMs += 100;
    controller.handleEnter();
    assert.equal(host.clipboardWrites.at(-1), "Please check @src/engine/mod.rs ");

    await controller.close();
  });

  it("renders atomic preview pills, amber token_warnings banner, and restores lossless final_rewrite on Tab and Accept & Send", async () => {
    const host = new FakeHerdrHost();
    let inputVal = "";
    let focusedCount = 0;

    const controller = new CoachComposerController(host, DEFAULT_BINS, {
      onSetInputValue: (v) => {
        inputVal = v;
      },
      onFocusInput: () => {
        focusedCount++;
      },
    });
    await bootAuthenticated(host, controller);

    const rawCode = "```rust\nfn main() {\n    panic!();\n}\n```";
    const rawTrace =
      "TypeError: boom\n    at foo (/app/a.ts:10:2)\n    at bar (/app/b.ts:20:4)\n    at baz (/app/c.ts:30:6)";
    const rawDraft = `fix code:\n${rawCode}\nand error:\n${rawTrace}\nin @src/auth.rs`;
    const previewRewrite =
      "Please fix this code:\n[code · 5 lines]\nand investigate the error:\n[trace · 4 lines]\nin src/auth.rs";
    const finalRewrite = `Please fix this code:\n${rawCode}\nand investigate the error:\n${rawTrace}\nin src/auth.rs`;

    controller.onDraftChanged(rawDraft);
    controller.handleEnter();
    await flushMicrotasks();

    const req = JSON.parse(host.lastWs!.sent.at(-1)!);
    host.lastWs!.pushIncoming({
      type: "coach.status",
      request_id: req.request_id,
      status: "rewrite",
    });
    host.lastWs!.pushIncoming({
      type: "coach.rewrite_delta",
      request_id: req.request_id,
      delta: "Please fix this code:\n[code · 5 lines]\n",
    });
    host.lastWs!.pushIncoming({
      type: "coach.rewrite_delta",
      request_id: req.request_id,
      delta: "and investigate the error:\n[trace · 4 lines]\nin src/auth.rs",
    });
    await flushMicrotasks();

    // Streaming preview parses atomic pills without splitting `[code · 5 lines]` across whitespace
    const streamingLines = parsePreviewLines(
      controller.getSnapshot().previewRewrite,
      [],
      false,
    );
    assert.equal(streamingLines.length, 5);
    assert.deepEqual(streamingLines[1], [
      { kind: "pill", pillKind: "code", text: "[code · 5 lines]", changed: false },
    ]);
    assert.deepEqual(streamingLines[3], [
      { kind: "pill", pillKind: "trace", text: "[trace · 4 lines]", changed: false },
    ]);

    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: req.request_id,
      status: "rewrite",
      preview_rewrite: previewRewrite,
      final_rewrite: finalRewrite,
      rewrite_segments: [
        { text: "Please ", changed: true },
        { text: "fix ", changed: false },
        { text: "this ", changed: true },
        { text: "code:\n[code · 5 lines]\nand ", changed: false },
        { text: "investigate the ", changed: true },
        { text: "error:\n[trace · 4 lines]\nin src/auth.rs", changed: false },
      ],
      chips: [],
      notes: ["已保留代码块并优化措辞"],
      token_warnings: ["Token altered or omitted: @src/auth.rs"],
      cached: false,
      timing_ms: { ttft: 310, total: 640 },
    });
    await flushMicrotasks();

    const snap = controller.getSnapshot();
    assert.equal(snap.previewRewrite, previewRewrite);
    assert.equal(snap.finalRewrite, finalRewrite);
    assert.deepEqual(snap.tokenWarnings, [
      "Token altered or omitted: @src/auth.rs",
    ]);

    // Ready preview preserves both atomic pills AND changed-span emphasis across lines
    const readyLines = parsePreviewLines(
      snap.previewRewrite,
      snap.rewriteSegments,
      true,
    );
    assert.equal(readyLines.length, 5);
    assert.ok(readyLines[0].some((p) => p.kind === "text" && p.changed && p.text.includes("Please")));
    assert.deepEqual(readyLines[1], [
      { kind: "pill", pillKind: "code", text: "[code · 5 lines]", changed: false },
    ]);
    assert.ok(
      readyLines[2].some((p) => p.kind === "text" && p.changed && p.text.includes("investigate")),
    );
    assert.deepEqual(readyLines[3], [
      { kind: "pill", pillKind: "trace", text: "[trace · 4 lines]", changed: false },
    ]);

    // Amber warning banner copy advises Tab to edit and Cmd/Ctrl+Enter to Send Raw
    const macBanner = formatTokenWarningBanner("⌘↵");
    assert.match(macBanner, /Tab/i);
    assert.match(macBanner, /⌘↵/);
    const winBanner = formatTokenWarningBanner("Ctrl+↵");
    assert.match(winBanner, /Tab/i);
    assert.match(winBanner, /Ctrl\+↵/);

    // Tab (Apply to Edit) copies LOSSLESS final_rewrite (not pill preview!) into TextareaState
    controller.handleApplyToEdit();
    assert.equal(inputVal, finalRewrite);
    assert.ok(!inputVal.includes("[code · 5 lines]"));
    assert.ok(inputVal.includes(rawCode));
    assert.ok(inputVal.includes(rawTrace));
    assert.equal(focusedCount, 1);
    assert.equal(controller.getSnapshot().coachFresh, false);
    assert.equal(controller.getSnapshot().hasRewrite, false);

    // Accept & Send (Double-Enter) also injects LOSSLESS final_rewrite (never preview pills)
    controller.onDraftChanged(rawDraft);
    controller.handleEnter();
    await flushMicrotasks();
    const req2 = JSON.parse(host.lastWs!.sent.at(-1)!);
    host.lastWs!.pushIncoming({
      type: "coach.done",
      request_id: req2.request_id,
      status: "rewrite",
      preview_rewrite: previewRewrite,
      final_rewrite: finalRewrite,
      rewrite_segments: [],
      chips: [],
      notes: [],
      token_warnings: [],
      cached: false,
      timing_ms: { ttft: 200, total: 400 },
    });
    await flushMicrotasks();

    controller.handleEnter();
    host.nowMs += 100;
    controller.handleEnter();
    assert.equal(host.clipboardWrites.at(-1), finalRewrite);
    assert.ok(!host.clipboardWrites.at(-1)!.includes("[code · 5 lines]"));

    await controller.close();
  });
});
