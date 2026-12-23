import {
  resolveEnsureBinary,
  type HerdrHost,
  type HostTimer,
  type HostWebSocket,
  type InstallBins,
  type PaneSummary,
  type WindowMouseUpEvent,
} from "../../shared/herdr-host";
import {
  BLOCK_ID,
  CLIPBOARD_RESTORE_MS,
  DEFAULT_AVAILABLE_BACKENDS,
  DEFAULT_EXPANDED_PX,
  DEFAULT_LOOKUP_CONFIG,
  DOUBLE_ENTER_MS,
  FOCUS_HANDOFF_MS,
  MIN_EXPANDED_PX,
  MIN_HERDR_VERSION,
  PASTE_GAP_MS,
  PROTOCOL_VERSION,
  RAIL_PX,
  isVersionOlder,
  type ClientFrame,
  type CoachChip,
  type CoachStatus,
  type DaemonHealth,
  type EnsureOutput,
  type ErrorClass,
  type LookupConfig,
  type RewriteSegment,
  type ServerFrame,
  type TimingMs,
} from "../../shared/protocol";
import { SelectionLookupController } from "./lookup-controller";
import { applyTrailingSpaceGuard } from "./protection";

export interface ComposerCallbacks {
  onFocusInput?: () => void;
  onBlurInput?: () => void;
  onSetInputValue?: (value: string) => void;
  onFocusTargetPane?: () => void;
}

export interface TargetPane {
  pane: string | null;
  terminal: string;
  space: string;
  tab: string;
  label: string;
}

export type CoachPhase = "idle" | "loading" | "streaming" | "ready" | "error";

export interface ComposerSnapshot {
  health: DaemonHealth;
  connected: boolean;
  backend: string;
  model: string;
  detail: string | null;
  configWarning: string | null;
  availableBackends: string[];
  backendPickerOpen: boolean;
  lookupConfig: LookupConfig;
  badges: string[];
  lookupPaused: boolean;
  blockWidth: number;
  blockHeight: number;
  rememberedExpandedPx: number;
  collapsed: boolean;
  inputFocused: boolean;
  hotkeyHint: string;
  sendRawHint: string;
  targetLabel: string | null;
  draft: string;
  coachPhase: CoachPhase;
  coachStatus: CoachStatus | null;
  coachFresh: boolean;
  coachStale: boolean;
  hasRewrite: boolean;
  enterArmed: boolean;
  previewRewrite: string;
  finalRewrite: string;
  rewriteSegments: RewriteSegment[];
  chips: CoachChip[];
  notes: string[];
  tokenWarnings: string[];
  coachError: string | null;
  coachErrorHint: string | null;
  coachErrorClass: ErrorClass | null;
  coachTiming: TimingMs | null;
  coachCached: boolean;
  primaryLabel: string;
  primaryHint: string;
}

interface LayoutNodeLike {
  id?: string;
  size?: { px?: number };
  children?: LayoutNodeLike[];
}

function findLayoutNode(node: unknown, id: string): LayoutNodeLike | null {
  if (!node || typeof node !== "object") return null;
  const candidate = node as LayoutNodeLike;
  if (candidate.id === id) return candidate;
  if (Array.isArray(candidate.children)) {
    for (const child of candidate.children) {
      const found = findLayoutNode(child, id);
      if (found) return found;
    }
  }
  return null;
}

function decodeWsMessage(raw: string | Uint8Array): string {
  if (typeof raw === "string") return raw;
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    out += String.fromCharCode(raw[i]);
  }
  return out;
}

/**
 * Strips ESC (`\x1b`) and C0 control bytes (other than `\n` and `\t`) and
 * normalizes `\r\n` / `\r` -> `\n` prior to stock-Herdr PTY bracketed paste.
 */
export function sanitizeForPtyInjection(raw: string): string {
  return raw
    .replace(/\r\n?/g, "\n")
    .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, "");
}

function formatTargetLabel(pane: PaneSummary | undefined, terminal: string): string {
  const genericKeys = new Set(["program", "shell", "agent"]);
  const app = pane?.app?.trim() || "";
  const progKey = pane?.program?.key?.trim() || "";
  const progName = pane?.program?.name?.trim() || "";
  const paneName = pane?.name?.trim() || "";
  const title = pane?.title?.trim() || "";

  let base = app;
  if (!base && progKey && !genericKeys.has(progKey)) {
    base = progKey;
  }
  if (!base) {
    base = progName || paneName || title || terminal;
  }

  let label = base;
  if (paneName && paneName.toLowerCase() !== base.toLowerCase()) {
    label = `${base} · ${paneName}`;
  }
  return label.length > 28 ? `${label.slice(0, 27)}…` : label;
}

function formatOneLineFix(message: string, hint: string): string {
  const cleanHint = hint.trim();
  const cleanMsg = message.trim();
  const chosen = cleanHint || cleanMsg;
  return chosen.split(/\r?\n/)[0]?.trim() || chosen;
}

export class CoachComposerController {
  private readonly host: HerdrHost;
  private readonly bins: InstallBins;
  private readonly callbacks: ComposerCallbacks;
  private readonly lookup: SelectionLookupController;

  private ws: HostWebSocket | null = null;
  private wsAuthed = false;
  private authRejected = false;
  private closing = false;
  private selfHealAttempted = false;
  private bootGeneration = 0;

  private health: DaemonHealth = "warming";
  private backend = "auto";
  private model = "";
  private detail: string | null = "Starting Companion Daemon…";
  private configWarning: string | null = null;
  private lastToastedConfigWarning: string | null = null;
  private availableBackends: string[] = [...DEFAULT_AVAILABLE_BACKENDS];
  private backendPickerOpen = false;
  private lookupConfig: LookupConfig = { ...DEFAULT_LOOKUP_CONFIG };
  private daemonBadges: string[] = [];
  private herdrVersionBadge: string | null = null;
  private protocolMismatchBadge: string | null = null;
  private lookupPaused = false;

  private blockWidth = 900;
  private blockHeight = DEFAULT_EXPANDED_PX;
  private rememberedExpandedPx = DEFAULT_EXPANDED_PX;
  private inputFocused = false;
  private toggleArmedCollapse = false;

  private lastTarget: TargetPane | null = null;

  private draft = "";
  private nextReqId = 1;
  private activeCoachReqId = 0;
  private coachForDraft = "";
  private dirtyAfterApply = false;
  private coachPhase: CoachPhase = "idle";
  private coachStatus: CoachStatus | null = null;
  private coachPreview = "";
  private coachFinalRewrite = "";
  private coachSegments: RewriteSegment[] = [];
  private coachChips: CoachChip[] = [];
  private coachNotes: string[] = [];
  private coachWarnings: string[] = [];
  private coachError: string | null = null;
  private coachErrorHint: string | null = null;
  private coachErrorClass: ErrorClass | null = null;
  private coachTiming: TimingMs | null = null;
  private coachCached = false;

  private enterArmedUntil = 0;
  private enterArmTimer: HostTimer | null = null;
  private focusTimer: HostTimer | null = null;
  private selfHealTimer: HostTimer | null = null;
  private injectTimers: HostTimer[] = [];

  constructor(
    host: HerdrHost,
    bins: InstallBins,
    callbacks: ComposerCallbacks = {},
  ) {
    this.host = host;
    this.bins = bins;
    this.callbacks = callbacks;
    this.lookup = new SelectionLookupController(host, {
      isAuthed: () => this.wsAuthed,
      isWarming: () => this.health === "warming",
      isLookupPaused: () => this.lookupPaused,
      isInputFocused: () => this.inputFocused,
      getComposerBlockHeight: () => this.currentBlockPx(),
      nextRequestId: () => this.nextReqId++,
      sendFrame: (frame) => this.sendFrame(frame),
    });
  }

  init(): void {
    if (this.host.checking()) return;

    this.syncFocusedTarget();
    this.checkHerdrVersion(MIN_HERDR_VERSION);
    this.listenCommands();
    this.host.spawn(() => this.bootDaemon());
  }

  async close(): Promise<void> {
    this.closing = true;
    this.lookup.dispose();
    this.cancelTimers();
    const socket = this.ws;
    this.ws = null;
    this.wsAuthed = false;
    if (socket) {
      try {
        await socket.close();
      } catch {
        // Ignore close errors during teardown.
      }
    }
  }

  /**
   * Pure target-pane reader: safe to call from `render()` (never calls notifyRender or WS).
   */
  syncFocusedTarget(): void {
    const f = this.host.focused();
    if (!f?.terminal) return;
    const allPanes = this.host.panes();
    const match = allPanes.find(
      (p) => (f.pane !== null && p.pane === f.pane) || p.terminal === f.terminal,
    );
    const label = formatTargetLabel(match, f.terminal);
    this.lastTarget = {
      pane: f.pane,
      terminal: f.terminal,
      space: f.space,
      tab: f.tab,
      label,
    };
  }

  setInputFocused(focused: boolean): void {
    this.inputFocused = focused;
    if (focused) {
      this.toggleArmedCollapse = false;
    } else {
      this.disarmDoubleEnter();
    }
  }

  onDraftChanged(nextDraft: string): void {
    if (nextDraft === this.draft) return;
    this.draft = nextDraft;
    this.dirtyAfterApply = false;
    this.disarmDoubleEnter();

    if (this.coachPhase === "loading" || this.coachPhase === "streaming") {
      this.cancelCoachingInternal();
    } else if (!nextDraft.trim() && this.coachPhase !== "idle") {
      this.resetCoachingState();
    }

    this.host.notifyRender();
  }

  onBlockResized(width: number, height: number): void {
    const heightChanged = Math.abs(height - this.blockHeight) > 2;
    const widthChanged = Math.abs(width - this.blockWidth) > 4;
    if (!heightChanged && !widthChanged) return;

    this.blockWidth = width;
    this.blockHeight = height;

    if (height > RAIL_PX + 24) {
      const rounded = Math.max(MIN_EXPANDED_PX, Math.round(height));
      if (Math.abs(rounded - this.rememberedExpandedPx) >= 4) {
        this.rememberedExpandedPx = rounded;
        this.sendFrame({
          type: "state.update",
          expanded_height_px: rounded,
        });
      }
    }

    this.host.notifyRender();
  }

  handleCommand(cmd: string): void {
    switch (cmd) {
      case "toggle":
        this.toggleCollapse();
        break;
      case "focus":
        this.expand();
        break;
      case "toggle-lookup":
        this.toggleLookupPaused();
        break;
      case "switch-backend":
        this.openBackendPicker();
        break;
      default:
        break;
    }
  }

  openBackendPicker(): void {
    this.backendPickerOpen = true;
    if (this.currentBlockPx() <= RAIL_PX + 10) {
      this.expand();
    } else {
      this.host.notifyRender();
    }
  }

  toggleBackendPicker(): void {
    if (this.backendPickerOpen) {
      this.closeBackendPicker();
    } else {
      this.openBackendPicker();
    }
  }

  closeBackendPicker(): void {
    if (!this.backendPickerOpen) return;
    this.backendPickerOpen = false;
    this.host.notifyRender();
  }

  selectBackend(backend: string): void {
    const target = backend.trim();
    if (!target) return;
    this.backendPickerOpen = false;
    if (!this.wsAuthed) {
      this.host.notifyToast({
        title: "Prompt Coach",
        body: "Companion Daemon not connected. Reconnect or run `herdr-coach use " + target + "`.",
        level: "warning",
        timeout: 4000,
      });
      this.host.notifyRender();
      return;
    }
    this.sendFrame({
      type: "backend.switch",
      backend: target,
    });
    this.host.notifyRender();
  }

  toggleCollapse(): void {
    const curPx = this.currentBlockPx();
    if (curPx <= RAIL_PX + 10) {
      this.expand();
    } else if (!this.inputFocused && !this.toggleArmedCollapse) {
      this.toggleArmedCollapse = true;
      this.syncFocusedTarget();
      this.callbacks.onFocusInput?.();
      this.host.notifyRender();
    } else {
      this.collapse();
    }
  }

  expand(): void {
    this.toggleArmedCollapse = false;
    this.syncFocusedTarget();
    const targetPx = Math.max(
      MIN_EXPANDED_PX,
      this.rememberedExpandedPx || DEFAULT_EXPANDED_PX,
    );
    this.host.run("layout.resize", { id: BLOCK_ID, px: targetPx });
    this.blockHeight = targetPx;
    if (this.focusTimer) {
      this.focusTimer.cancel();
    }
    this.focusTimer = this.host.scheduleAfter(40, () => {
      this.focusTimer = null;
      this.callbacks.onFocusInput?.();
      this.host.notifyRender();
    });
    this.host.notifyRender();
  }

  collapse(): void {
    this.toggleArmedCollapse = false;
    this.disarmDoubleEnter();
    const curPx = this.currentBlockPx();
    if (curPx > RAIL_PX + 20) {
      this.rememberedExpandedPx = Math.max(MIN_EXPANDED_PX, Math.round(curPx));
    }
    this.callbacks.onBlurInput?.();
    this.host.run("layout.resize", { id: BLOCK_ID, px: RAIL_PX });
    this.blockHeight = RAIL_PX;
    this.focusTargetPane();
    this.host.notifyRender();
  }

  toggleLookupPaused(): void {
    this.lookupPaused = !this.lookupPaused;
    this.lookup.onPausedChanged(this.lookupPaused);
    this.sendFrame({
      type: "state.update",
      lookup_paused: this.lookupPaused,
    });
    this.host.notifyRender();
  }

  onWindowMouseUp(event: WindowMouseUpEvent): void {
    this.lookup.onWindowMouseUp(event);
  }

  /**
   * Plain `Enter` inside `CoachComposer > Input`:
   * - Uncoached / dirty draft -> Beat 1 (request coaching)
   * - Fresh result ready -> Beat 2 (`↵↵` within 600ms armed window to send)
   */
  handleEnter(): void {
    if (!this.draft.trim()) return;
    if (this.coachPhase === "loading" || this.coachPhase === "streaming") return;

    if (this.isCoachFresh()) {
      if (this.isEnterArmed()) {
        this.disarmDoubleEnter();
        const toSend =
          this.coachStatus === "natural"
            ? this.draft
            : this.coachFinalRewrite || this.draft;
        this.injectIntoTerminal(toSend);
      } else {
        this.disarmDoubleEnter();
        this.enterArmedUntil = this.host.now() + DOUBLE_ENTER_MS;
        this.enterArmTimer = this.host.scheduleAfter(DOUBLE_ENTER_MS, () => {
          this.enterArmTimer = null;
          this.enterArmedUntil = 0;
          this.host.notifyRender();
        });
        this.host.notifyRender();
      }
      return;
    }

    this.disarmDoubleEnter();
    this.requestCoaching(false);
  }

  /**
   * Primary footer button click: single-click sends immediately when fresh, or
   * starts coaching when uncoached/dirty.
   */
  handlePrimaryAction(): void {
    if (!this.draft.trim()) return;
    if (this.coachPhase === "loading" || this.coachPhase === "streaming") return;
    this.disarmDoubleEnter();

    if (this.isCoachFresh()) {
      const toSend =
        this.coachStatus === "natural"
          ? this.draft
          : this.coachFinalRewrite || this.draft;
      this.injectIntoTerminal(toSend);
      return;
    }
    this.requestCoaching(false);
  }

  /**
   * `Cmd+Enter` (macOS) / `Ctrl+Enter` (Windows & Linux) or `Send Raw` footer button:
   * Always sends the original Prompt Draft directly, even on backend error or while streaming.
   */
  handleSendRaw(): void {
    if (!this.draft.trim()) return;
    this.disarmDoubleEnter();
    if (this.coachPhase === "loading" || this.coachPhase === "streaming") {
      this.cancelCoachingInternal();
    }
    this.injectIntoTerminal(this.draft);
  }

  /**
   * `Tab` inside `CoachHasRewrite > Input` or `Apply to Edit` footer button:
   * Copies `final_rewrite` into TextareaState, marks draft dirty (resets Enter to Beat 1),
   * and focuses textarea.
   */
  handleApplyToEdit(): void {
    if (!this.hasReadyRewrite()) return;
    this.disarmDoubleEnter();
    const rewrite = this.coachFinalRewrite;
    this.draft = rewrite;
    this.dirtyAfterApply = true;
    this.callbacks.onSetInputValue?.(rewrite);
    this.callbacks.onFocusInput?.();
    this.host.notifyRender();
  }

  /**
   * `Esc` inside `CoachComposer`:
   * - If coaching in-flight: cancels request, keeping draft intact.
   * - Otherwise: blurs input and returns focus to target terminal pane, keeping draft intact
   *   and never auto-collapsing the block.
   */
  handleEscape(): void {
    this.disarmDoubleEnter();
    if (this.backendPickerOpen) {
      this.backendPickerOpen = false;
      this.host.notifyRender();
      return;
    }
    if (this.cancelCoaching()) {
      return;
    }
    this.callbacks.onBlurInput?.();
    this.focusTargetPane();
    this.host.notifyRender();
  }

  requestCoaching(bypassCache = false): void {
    if (!this.draft.trim()) return;
    this.disarmDoubleEnter();

    if (!this.wsAuthed) {
      this.coachPhase = "error";
      this.coachError = "Companion Daemon not connected.";
      this.coachErrorHint = "Click the status dot to reconnect, or press Send Raw.";
      this.coachErrorClass = "transient_or_process_error";
      this.host.notifyRender();
      return;
    }

    const reqId = this.nextReqId++;
    this.activeCoachReqId = reqId;
    this.coachForDraft = this.draft;
    this.dirtyAfterApply = false;
    this.coachPhase = "loading";
    this.coachStatus = null;
    this.coachPreview = "";
    this.coachFinalRewrite = "";
    this.coachSegments = [];
    this.coachChips = [];
    this.coachNotes = [];
    this.coachWarnings = [];
    this.coachError = null;
    this.coachErrorHint = null;
    this.coachErrorClass = null;
    this.coachTiming = null;
    this.coachCached = false;
    this.host.notifyRender();

    this.sendFrame({
      type: "coach.request",
      request_id: reqId,
      draft: this.draft,
      bypass_cache: bypassCache,
    });
  }

  cancelCoaching(): boolean {
    if (this.cancelCoachingInternal()) {
      this.host.notifyRender();
      return true;
    }
    return false;
  }

  triggerReconnect(): void {
    this.selfHealAttempted = false;
    this.host.spawn(() => this.bootDaemon());
  }

  async bootDaemon(): Promise<void> {
    if (this.closing) return;

    if (this.selfHealTimer) {
      this.selfHealTimer.cancel();
      this.selfHealTimer = null;
    }

    const gen = ++this.bootGeneration;
    this.authRejected = false;
    this.health = "warming";
    this.detail = "Starting Companion Daemon…";
    this.host.notifyRender();

    const prevWs = this.ws;
    this.ws = null;
    this.wsAuthed = false;
    if (prevWs) {
      try {
        await prevWs.close();
      } catch {
        // Ignore previous socket close errors.
      }
    }

    try {
      const bin = resolveEnsureBinary(this.host.settings(), this.bins);
      const res = await this.host.exec(bin, ["ensure"], { timeout: 8000 });
      if (this.closing || gen !== this.bootGeneration) return;

      if (res.code !== 0) {
        throw new Error(res.stderr.trim() || `herdr-coach ensure exited ${res.code}`);
      }

      const info = JSON.parse(res.stdout.trim()) as EnsureOutput;
      if (
        typeof info.port !== "number" ||
        typeof info.token !== "string" ||
        !info.token
      ) {
        throw new Error("Invalid output from herdr-coach ensure");
      }

      const ws = await this.host.connectWebSocket(`ws://127.0.0.1:${info.port}`);
      if (this.closing || gen !== this.bootGeneration) {
        try {
          await ws.close();
        } catch {
          // Ignore.
        }
        return;
      }

      this.ws = ws;
      await ws.write(
        JSON.stringify({
          type: "auth",
          token: info.token,
          protocol_version: PROTOCOL_VERSION,
          client: "coach-composer",
        } satisfies ClientFrame),
      );
      this.host.notifyRender();
      this.host.spawn(() => this.readLoop(ws, gen));
    } catch (err) {
      if (this.closing || gen !== this.bootGeneration) return;
      this.health = "error";
      this.detail = err instanceof Error ? err.message : String(err);
      this.host.notifyRender();
    }
  }

  getSnapshot(): ComposerSnapshot {
    const badges = [...this.daemonBadges];
    if (this.herdrVersionBadge && !badges.includes(this.herdrVersionBadge)) {
      badges.push(this.herdrVersionBadge);
    }
    if (this.protocolMismatchBadge && !badges.includes(this.protocolMismatchBadge)) {
      badges.push(this.protocolMismatchBadge);
    }
    const isMac = this.host.platform() === "macos";
    const hotkeyHint = isMac ? "⌘J" : "Ctrl+Shift+J";
    const sendRawHint = isMac ? "⌘↵" : "Ctrl+↵";
    const fresh = this.isCoachFresh();
    const stale =
      this.coachPhase === "ready" && !fresh && this.draft.trim().length > 0;
    const hasRewrite = this.hasReadyRewrite();
    const armed = this.isEnterArmed();

    let primaryLabel = "Coach";
    let primaryHint = "↵";
    if (armed) {
      primaryLabel = "Press Enter again to send";
      primaryHint = "↵";
    } else if (fresh) {
      primaryLabel =
        this.coachStatus === "natural" ? "Send Natural" : "Accept & Send";
      primaryHint = "↵↵";
    }

    return {
      health: this.health,
      connected: this.wsAuthed,
      backend: this.backend,
      model: this.model,
      detail: this.detail,
      configWarning: this.configWarning,
      availableBackends: [...this.availableBackends],
      backendPickerOpen: this.backendPickerOpen,
      lookupConfig: { ...this.lookupConfig },
      badges,
      lookupPaused: this.lookupPaused,
      blockWidth: this.blockWidth,
      blockHeight: this.blockHeight,
      rememberedExpandedPx: this.rememberedExpandedPx,
      collapsed: this.blockHeight <= RAIL_PX + 12,
      inputFocused: this.inputFocused,
      hotkeyHint,
      sendRawHint,
      targetLabel: this.lastTarget?.label ?? null,
      draft: this.draft,
      coachPhase: this.coachPhase,
      coachStatus: this.coachStatus,
      coachFresh: fresh,
      coachStale: stale,
      hasRewrite,
      enterArmed: armed,
      previewRewrite: this.coachPreview,
      finalRewrite: this.coachFinalRewrite,
      rewriteSegments: this.coachSegments,
      chips: this.coachChips,
      notes: this.coachNotes,
      tokenWarnings: this.coachWarnings,
      coachError: this.coachError,
      coachErrorHint: this.coachErrorHint,
      coachErrorClass: this.coachErrorClass,
      coachTiming: this.coachTiming,
      coachCached: this.coachCached,
      primaryLabel,
      primaryHint,
    };
  }

  private isCoachFresh(): boolean {
    return (
      this.coachPhase === "ready" &&
      !this.dirtyAfterApply &&
      this.coachForDraft === this.draft &&
      this.draft.trim().length > 0
    );
  }

  private hasReadyRewrite(): boolean {
    return (
      this.isCoachFresh() &&
      this.coachStatus === "rewrite" &&
      this.coachFinalRewrite.length > 0
    );
  }

  private isEnterArmed(): boolean {
    return this.enterArmedUntil > this.host.now() && this.isCoachFresh();
  }

  private disarmDoubleEnter(): void {
    this.enterArmedUntil = 0;
    if (this.enterArmTimer) {
      this.enterArmTimer.cancel();
      this.enterArmTimer = null;
    }
  }

  private cancelCoachingInternal(): boolean {
    if (this.coachPhase !== "loading" && this.coachPhase !== "streaming") {
      return false;
    }
    const reqId = this.activeCoachReqId;
    this.activeCoachReqId = 0;
    this.coachPhase = "idle";
    if (reqId > 0) {
      this.sendFrame({
        type: "request.cancel",
        lane: "coach",
        request_id: reqId,
      });
    }
    return true;
  }

  private resetCoachingState(): void {
    this.activeCoachReqId = 0;
    this.coachForDraft = "";
    this.dirtyAfterApply = false;
    this.coachPhase = "idle";
    this.coachStatus = null;
    this.coachPreview = "";
    this.coachFinalRewrite = "";
    this.coachSegments = [];
    this.coachChips = [];
    this.coachNotes = [];
    this.coachWarnings = [];
    this.coachError = null;
    this.coachErrorHint = null;
    this.coachErrorClass = null;
    this.coachTiming = null;
    this.coachCached = false;
  }

  private focusTargetPane(): void {
    if (this.lastTarget?.pane) {
      this.host.run("pane.focus", { pane: this.lastTarget.pane });
    } else if (this.lastTarget?.terminal) {
      this.host.run("pane.focus", { terminal: this.lastTarget.terminal });
    } else {
      this.callbacks.onFocusTargetPane?.();
    }
  }

  private injectIntoTerminal(rawText: string): void {
    const target = this.lastTarget;
    if (!target?.terminal) {
      this.host.notifyToast({
        title: "Prompt Coach",
        body: "Focus a terminal pane first so Prompt Coach knows which Coding Agent to send to.",
        level: "warning",
        timeout: 2500,
      });
      return;
    }

    const sanitized = applyTrailingSpaceGuard(sanitizeForPtyInjection(rawText));
    if (!sanitized) return;

    const prevClip = this.host.readClipboard();
    this.host.writeClipboard(sanitized);

    // Clear sent Prompt Draft & card while keeping the docked block expanded.
    this.draft = "";
    this.resetCoachingState();
    this.callbacks.onSetInputValue?.("");
    this.callbacks.onBlurInput?.();
    this.focusTargetPane();
    this.host.notifyRender();

    // Stock-Herdr bracketed paste timing sequence:
    // 35ms focus handoff -> terminal.paste -> 200ms PASTE_GAP -> enter -> 120ms clipboard restore
    const terminalId = target.terminal;
    const t1 = this.host.scheduleAfter(FOCUS_HANDOFF_MS, () => {
      this.removeInjectTimer(t1);
      if (this.closing) return;
      this.host.run("terminal.paste");

      const t2 = this.host.scheduleAfter(PASTE_GAP_MS, () => {
        this.removeInjectTimer(t2);
        if (this.closing) return;
        this.host.run("terminal.send_key", {
          keys: "enter",
          terminal: terminalId,
        });

        const t3 = this.host.scheduleAfter(CLIPBOARD_RESTORE_MS, () => {
          this.removeInjectTimer(t3);
          if (this.closing) return;
          if (prevClip !== undefined) {
            this.host.writeClipboard(prevClip);
          }
        });
        this.injectTimers.push(t3);
      });
      this.injectTimers.push(t2);
    });
    this.injectTimers.push(t1);
  }

  private removeInjectTimer(timer: HostTimer): void {
    const idx = this.injectTimers.indexOf(timer);
    if (idx !== -1) {
      this.injectTimers.splice(idx, 1);
    }
  }

  private currentBlockPx(): number {
    const node = findLayoutNode(this.host.layout(), BLOCK_ID);
    return node?.size?.px ?? this.blockHeight;
  }

  private checkHerdrVersion(minVersion: string): void {
    const appVer = this.host.updates()?.app?.version;
    if (appVer && isVersionOlder(appVer, minVersion)) {
      this.herdrVersionBadge = "Herdr too old";
    } else {
      this.herdrVersionBadge = null;
    }
  }

  private listenCommands(): void {
    this.host.spawn(async () => {
      while (!this.closing) {
        try {
          const cmd = await this.host.nextCommand();
          if (this.closing) return;
          this.handleCommand(cmd);
        } catch {
          return;
        }
      }
    });
  }

  private async readLoop(ws: HostWebSocket, gen: number): Promise<void> {
    try {
      while (!this.closing && this.ws === ws && gen === this.bootGeneration) {
        const raw = await ws.read();
        if (this.closing || this.ws !== ws || gen !== this.bootGeneration) return;
        const text = decodeWsMessage(raw);
        let frame: ServerFrame;
        try {
          frame = JSON.parse(text) as ServerFrame;
        } catch {
          continue;
        }
        this.onServerFrame(frame);
        if (this.authRejected) {
          this.ws = null;
          return;
        }
      }
    } catch {
      if (this.closing || this.ws !== ws || gen !== this.bootGeneration) return;
      const wasAuthed = this.wsAuthed;
      this.ws = null;
      this.wsAuthed = false;

      if (this.authRejected) {
        return;
      }

      if (this.coachPhase === "loading" || this.coachPhase === "streaming") {
        this.activeCoachReqId = 0;
        this.coachPhase = "error";
        this.coachError = "Companion Daemon connection dropped.";
        this.coachErrorHint = "Reconnecting — click Retry or press Send Raw.";
        this.coachErrorClass = "transient_or_process_error";
      }
      this.lookup.onConnectionDropped();

      if (wasAuthed && !this.selfHealAttempted) {
        this.selfHealAttempted = true;
        this.health = "warming";
        this.detail = "Reconnecting to Companion Daemon…";
        this.host.notifyRender();
        this.selfHealTimer = this.host.scheduleAfter(400, () => {
          this.selfHealTimer = null;
          this.host.spawn(() => this.bootDaemon());
        });
      } else {
        this.health = "error";
        this.detail = "Companion Daemon disconnected (click status dot to retry)";
        this.host.notifyRender();
      }
    }
  }

  private onServerFrame(frame: ServerFrame): void {
    switch (frame.type) {
      case "auth.ok":
        this.wsAuthed = true;
        this.selfHealAttempted = false;
        this.protocolMismatchBadge = null;
        this.lookupPaused = Boolean(frame.state?.lookup_paused);
        if (
          typeof frame.state?.expanded_height_px === "number" &&
          frame.state.expanded_height_px >= MIN_EXPANDED_PX
        ) {
          this.rememberedExpandedPx = frame.state.expanded_height_px;
          const curPx = this.currentBlockPx();
          if (
            curPx > RAIL_PX + 10 &&
            Math.abs(curPx - this.rememberedExpandedPx) >= 4
          ) {
            this.blockHeight = this.rememberedExpandedPx;
            this.host.run("layout.resize", {
              id: BLOCK_ID,
              px: this.rememberedExpandedPx,
            });
          }
        }
        if (frame.min_herdr_version) {
          this.checkHerdrVersion(frame.min_herdr_version);
        }
        this.applyStatus(frame.status);
        this.host.notifyRender();
        break;
      case "auth.error": {
        this.wsAuthed = false;
        this.authRejected = true;
        this.selfHealAttempted = true;
        this.health = "error";
        const failureClass: "setup_required" | "auth_failed" =
          frame.code === "protocol_mismatch" ? "setup_required" : "auth_failed";
        if (frame.code === "protocol_mismatch") {
          this.protocolMismatchBadge = "run herdr-coach sync";
          const rawMsg = frame.message?.trim() ?? "";
          this.detail = rawMsg.includes("run herdr-coach sync")
            ? rawMsg
            : rawMsg
              ? `${rawMsg} — run herdr-coach sync`
              : "Protocol mismatch — run herdr-coach sync";
        } else {
          this.protocolMismatchBadge = null;
          this.detail = frame.message || "Authentication failed";
        }
        this.lookup.applyDaemonStatus({
          health: "error",
          backend: this.backend,
          model: this.model,
          lookup_paused: this.lookupPaused,
          detail: this.detail,
          failure_class: failureClass,
        });
        this.host.notifyRender();
        break;
      }
      case "status.update":
        this.applyStatus(frame);
        this.host.notifyRender();
        break;
      case "coach.status":
        if (frame.request_id !== this.activeCoachReqId) return;
        this.coachStatus = frame.status;
        this.coachPhase = "streaming";
        this.host.notifyRender();
        break;
      case "coach.rewrite_delta":
        if (frame.request_id !== this.activeCoachReqId) return;
        this.coachPreview += frame.delta;
        this.coachPhase = "streaming";
        this.host.notifyRender();
        break;
      case "coach.chip":
        if (frame.request_id !== this.activeCoachReqId) return;
        this.coachChips = [...this.coachChips, { zh: frame.zh, en: frame.en }];
        this.coachPhase = "streaming";
        this.host.notifyRender();
        break;
      case "coach.note":
        if (frame.request_id !== this.activeCoachReqId) return;
        this.coachNotes = [...this.coachNotes, frame.text];
        this.coachPhase = "streaming";
        this.host.notifyRender();
        break;
      case "coach.done":
        if (frame.request_id !== this.activeCoachReqId) return;
        this.activeCoachReqId = 0;
        if (frame.status === "passthrough") {
          const toSend = frame.final_rewrite || this.draft;
          this.resetCoachingState();
          if (toSend.trim().length > 0) {
            this.injectIntoTerminal(toSend);
          } else {
            this.host.notifyRender();
          }
          break;
        }
        this.coachPhase = "ready";
        this.coachStatus = frame.status;
        this.coachPreview = frame.preview_rewrite;
        this.coachFinalRewrite = frame.final_rewrite;
        this.coachSegments = [...frame.rewrite_segments];
        this.coachChips = [...frame.chips];
        this.coachNotes = [...frame.notes];
        this.coachWarnings = [...frame.token_warnings];
        this.coachTiming = frame.timing_ms;
        this.coachCached = frame.cached;
        if (!frame.cached) {
          if (!this.configWarning && this.health !== "ready") {
            this.health = "ready";
            this.detail = null;
          }
          this.lookup.onManualCoachSucceeded();
        }
        this.host.notifyRender();
        break;
      case "request.cancelled":
        if (this.lookup.handleServerFrame(frame)) return;
        if (
          frame.lane === "coach" &&
          frame.request_id === this.activeCoachReqId
        ) {
          this.activeCoachReqId = 0;
          this.coachPhase = "idle";
          this.host.notifyRender();
        }
        break;
      case "request.error":
        if (frame.lane === "lookup") {
          const isActiveLookup = this.lookup.isActiveRequest(frame.request_id);
          if (isActiveLookup) {
            this.applyErrorClassToRail(
              frame.error_class,
              frame.message,
              frame.hint,
            );
          }
          this.lookup.handleServerFrame(frame);
          if (isActiveLookup) {
            this.host.notifyRender();
          }
          return;
        }
        if (
          frame.lane === "coach" &&
          frame.request_id === this.activeCoachReqId
        ) {
          this.activeCoachReqId = 0;
          this.coachPhase = "error";
          this.coachError = frame.message;
          this.coachErrorHint = frame.hint || null;
          this.coachErrorClass = frame.error_class;
          this.applyErrorClassToRail(
            frame.error_class,
            frame.message,
            frame.hint,
          );
          if (frame.error_class === "quota_or_rate_limited") {
            this.lookup.applyQuotaCooldown(frame.cooldown_ms);
          }
          this.host.notifyRender();
        }
        break;
      default:
        if (
          frame.type === "lookup.done" &&
          this.lookup.isActiveRequest(frame.request_id) &&
          !frame.cached &&
          !this.configWarning &&
          this.health !== "ready"
        ) {
          this.health = "ready";
          this.detail = null;
          this.host.notifyRender();
        }
        this.lookup.handleServerFrame(frame);
        break;
    }
  }

  private applyErrorClassToRail(
    errorClass: ErrorClass,
    message: string,
    hint: string,
  ): void {
    // Never overwrite an active Amber config.toml parse warning.
    if (this.configWarning) return;
    switch (errorClass) {
      case "setup_required":
      case "auth_failed":
        this.health = "error";
        this.detail = formatOneLineFix(message, hint);
        break;
      case "quota_or_rate_limited":
        this.health = "warning";
        this.detail = formatOneLineFix(message, hint);
        break;
      case "transient_or_process_error":
        if (message.toLowerCase().includes("circuit breaker")) {
          this.health = "error";
          this.detail = formatOneLineFix(message, hint);
        }
        // Ordinary transient errors keep the rail dot Green.
        break;
    }
  }

  private applyStatus(status: {
    health: DaemonHealth;
    backend: string;
    model: string;
    lookup_paused: boolean;
    lookup_suppressed_until_ms?: number | null;
    config_warning?: string | null;
    badges?: string[];
    detail?: string | null;
    available_backends?: string[];
    lookup_config?: LookupConfig | null;
  }): void {
    this.health = status.health;
    this.backend = status.backend || this.backend;
    this.model = status.model ?? "";
    this.lookupPaused = Boolean(status.lookup_paused);
    this.daemonBadges = Array.isArray(status.badges) ? [...status.badges] : [];
    this.detail = status.detail ?? null;
    if (
      Array.isArray(status.available_backends) &&
      status.available_backends.length > 0
    ) {
      this.availableBackends = [...status.available_backends];
    }
    if (status.lookup_config) {
      this.lookupConfig = { ...status.lookup_config };
    }
    this.lookup.applyDaemonStatus(status);

    const nextWarning = status.config_warning?.trim() || null;
    this.configWarning = nextWarning;
    if (nextWarning) {
      if (nextWarning !== this.lastToastedConfigWarning) {
        this.lastToastedConfigWarning = nextWarning;
        this.host.notifyToast({
          title: "Coach Config Warning",
          body: nextWarning,
          level: "warning",
          timeout: 5000,
        });
      }
    } else {
      this.lastToastedConfigWarning = null;
    }
  }

  private sendFrame(frame: ClientFrame): void {
    const ws = this.ws;
    if (!ws || !this.wsAuthed) return;
    this.host.spawn(async () => {
      try {
        await ws.write(JSON.stringify(frame));
      } catch {
        // Read loop observes disconnect and handles self-heal.
      }
    });
  }

  private cancelTimers(): void {
    this.disarmDoubleEnter();
    if (this.focusTimer) {
      this.focusTimer.cancel();
      this.focusTimer = null;
    }
    if (this.selfHealTimer) {
      this.selfHealTimer.cancel();
      this.selfHealTimer = null;
    }
    for (const t of this.injectTimers) {
      t.cancel();
    }
    this.injectTimers = [];
  }
}
