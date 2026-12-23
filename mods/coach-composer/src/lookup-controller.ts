import type {
  HerdrHost,
  HostTimer,
  PaneScroll,
  WindowMouseUpEvent,
} from "../../shared/herdr-host";
import {
  DEFAULT_LOOKUP_CONFIG,
  LOOKUP_DEFAULT_MAX_CHARS,
  LOOKUP_DEFAULT_MAX_LINES,
  LOOKUP_DEFAULT_SETTLE_MS,
  LOOKUP_MAX_H,
  LOOKUP_MAX_W,
  LOOKUP_POLL_MS,
  LOOKUP_QUOTA_COOLDOWN_MS,
  LOOKUP_TRANSIENT_DISMISS_MS,
  SHARED_LOOKUP_DISMISS,
  SHARED_LOOKUP_STATE,
  type ClientFrame,
  type DaemonHealth,
  type ErrorClass,
  type LookupConfig,
  type LookupSharedState,
  type ServerFrame,
} from "../../shared/protocol";
import {
  computeLookupAnchor,
  evaluateSkipRules,
  fetchSelectionAndContext,
  normalizeSelection,
  selectionSignature,
  type ExtractedSelection,
  type LookupAnchor,
  type NormalizedSelection,
} from "./lookup-extract";

export interface LookupBridge {
  isAuthed(): boolean;
  isWarming(): boolean;
  isLookupPaused(): boolean;
  isInputFocused(): boolean;
  getComposerBlockHeight(): number;
  nextRequestId(): number;
  sendFrame(frame: ClientFrame): void;
}

interface ActiveLookupMeta {
  reqId: number;
  terminal: string;
  pane: string | null;
  space: string;
  tab: string;
  sig: string;
  norm: NormalizedSelection;
  extracted: ExtractedSelection;
  scrollSnap: PaneScroll | null;
  anchor: LookupAnchor;
}

export class SelectionLookupController {
  private readonly host: HerdrHost;
  private readonly bridge: LookupBridge;

  private config: LookupConfig = { ...DEFAULT_LOOKUP_CONFIG };
  private activeOverlayId: string | null = null;
  private activeMeta: ActiveLookupMeta | null = null;
  private activeReqId = 0;
  private sharedState: LookupSharedState | null = null;
  private lastSeenDismiss: unknown = 0;
  private dismissedSig: string | null = null;

  private settleTimer: HostTimer | null = null;
  private pollTimer: HostTimer | null = null;
  private transientDismissTimer: HostTimer | null = null;

  private suppressedByFailure = false;
  private failureToastShown = false;
  private quotaCooldownUntilMs = 0;
  private lastBackendKey = "";
  private lastHealth: DaemonHealth = "warming";

  constructor(host: HerdrHost, bridge: LookupBridge) {
    this.host = host;
    this.bridge = bridge;
  }

  isActiveRequest(requestId: number): boolean {
    return this.activeReqId !== 0 && this.activeReqId === requestId;
  }

  applyDaemonStatus(status: {
    health: DaemonHealth;
    backend: string;
    model: string;
    lookup_paused: boolean;
    lookup_suppressed_until_ms?: number | null;
    lookup_config?: LookupConfig | null;
    detail?: string | null;
    failure_class?: "setup_required" | "auth_failed" | null;
  }): void {
    if (status.lookup_config) {
      this.config = {
        settle_ms:
          typeof status.lookup_config.settle_ms === "number" &&
          status.lookup_config.settle_ms >= 0
            ? status.lookup_config.settle_ms
            : LOOKUP_DEFAULT_SETTLE_MS,
        max_chars:
          typeof status.lookup_config.max_chars === "number" &&
          status.lookup_config.max_chars > 0
            ? status.lookup_config.max_chars
            : LOOKUP_DEFAULT_MAX_CHARS,
        max_lines:
          typeof status.lookup_config.max_lines === "number" &&
          status.lookup_config.max_lines > 0
            ? status.lookup_config.max_lines
            : LOOKUP_DEFAULT_MAX_LINES,
        enable_non_agent_panes:
          typeof status.lookup_config.enable_non_agent_panes === "boolean"
            ? status.lookup_config.enable_non_agent_panes
            : true,
      };
    }

    const backendKey = `${status.backend}|${status.model}`;
    if (this.lastBackendKey && backendKey !== this.lastBackendKey) {
      // Explicit backend/model switch clears prior suppression & quota cooldown.
      this.clearErrorSuppression();
    }
    this.lastBackendKey = backendKey;

    if (
      status.failure_class === "setup_required" ||
      status.failure_class === "auth_failed"
    ) {
      this.suppressForPersistentFailure(
        status.failure_class,
        status.detail ?? "Coach Backend unavailable",
        "",
      );
    }

    if (status.health === "ready") {
      this.suppressedByFailure = false;
      this.failureToastShown = false;
      if (
        this.lastHealth === "warning" &&
        !(
          typeof status.lookup_suppressed_until_ms === "number" &&
          status.lookup_suppressed_until_ms > this.host.now()
        )
      ) {
        this.quotaCooldownUntilMs = 0;
      }
    }
    this.lastHealth = status.health;

    if (
      typeof status.lookup_suppressed_until_ms === "number" &&
      status.lookup_suppressed_until_ms > this.quotaCooldownUntilMs
    ) {
      this.quotaCooldownUntilMs = status.lookup_suppressed_until_ms;
    }

    if (status.lookup_paused) {
      this.dismiss("paused");
    } else if (
      this.sharedState &&
      this.sharedState.phase === "loading" &&
      this.sharedState.warming !== (status.health === "warming")
    ) {
      this.publishState({
        ...this.sharedState,
        warming: status.health === "warming",
      });
    }
  }

  applyQuotaCooldown(cooldownMs?: number): void {
    const duration =
      typeof cooldownMs === "number" && cooldownMs > 0
        ? cooldownMs
        : LOOKUP_QUOTA_COOLDOWN_MS;
    this.quotaCooldownUntilMs = this.host.now() + duration;
  }

  onConnectionDropped(): void {
    if (
      this.activeReqId > 0 &&
      this.sharedState &&
      (this.sharedState.phase === "loading" || this.sharedState.phase === "streaming")
    ) {
      this.activeReqId = 0;
      this.publishState({
        ...this.sharedState,
        phase: "error",
        warming: false,
        error: "Companion Daemon connection dropped.",
      });
      this.scheduleTransientAutoDismiss();
    }
  }

  onManualCoachSucceeded(): void {
    this.clearErrorSuppression();
  }

  onPausedChanged(paused: boolean): void {
    if (paused) {
      this.cancelSettleTimer();
      this.dismiss("paused");
    }
  }

  onWindowMouseUp(event: WindowMouseUpEvent): void {
    if (this.host.checking()) return;

    this.cancelSettleTimer();

    const pos = event.position ?? { x: 100, y: 100 };
    if (this.isPointInsideOpenCard(pos)) {
      return;
    }
    if (this.isPointInsideComposer(pos) || this.bridge.isInputFocused()) {
      return;
    }

    const settleMs = this.config.settle_ms;
    this.settleTimer = this.host.scheduleAfter(settleMs, () => {
      this.settleTimer = null;
      this.handleSettledSelection(pos);
    });
  }

  handleServerFrame(frame: ServerFrame): boolean {
    switch (frame.type) {
      case "lookup.meta": {
        if (frame.request_id !== this.activeReqId || !this.sharedState) {
          return true;
        }
        this.publishState({
          ...this.sharedState,
          phase: "streaming",
          warming: false,
          kind: frame.kind,
          headword: frame.headword,
          ipa: frame.ipa,
          pos: frame.pos,
        });
        return true;
      }
      case "lookup.text_delta": {
        if (frame.request_id !== this.activeReqId || !this.sharedState) {
          return true;
        }
        const next: LookupSharedState = {
          ...this.sharedState,
          phase: "streaming",
          warming: false,
          meaning:
            frame.field === "meaning"
              ? this.sharedState.meaning + frame.delta
              : this.sharedState.meaning,
          note:
            frame.field === "note"
              ? this.sharedState.note + frame.delta
              : this.sharedState.note,
        };
        this.publishState(next);
        return true;
      }
      case "lookup.gloss": {
        if (frame.request_id !== this.activeReqId || !this.sharedState) {
          return true;
        }
        this.publishState({
          ...this.sharedState,
          phase: "streaming",
          warming: false,
          glosses: [
            ...this.sharedState.glosses,
            { en: frame.en, zh: frame.zh },
          ],
        });
        return true;
      }
      case "lookup.done": {
        if (frame.request_id !== this.activeReqId || !this.sharedState) {
          return true;
        }
        this.activeReqId = 0;
        if (!frame.cached) {
          this.clearErrorSuppression();
        }
        this.publishState({
          ...this.sharedState,
          phase: "done",
          warming: false,
          kind: frame.kind,
          headword: frame.headword,
          ipa: frame.ipa,
          pos: frame.pos,
          meaning: frame.meaning,
          note: frame.note,
          glosses: [...frame.glosses],
          error: null,
        });
        return true;
      }
      case "request.cancelled": {
        if (frame.lane !== "lookup") return false;
        if (frame.request_id === this.activeReqId) {
          this.activeReqId = 0;
        }
        return true;
      }
      case "request.error": {
        if (frame.lane !== "lookup") return false;
        if (frame.request_id !== this.activeReqId) return true;
        this.activeReqId = 0;
        this.handleLookupError(
          frame.error_class,
          frame.message,
          frame.hint,
          frame.cooldown_ms,
        );
        return true;
      }
      default:
        return false;
    }
  }

  dismiss(_reason: string): void {
    this.cancelPollTimer();
    this.cancelTransientDismissTimer();

    if (this.activeOverlayId) {
      const id = this.activeOverlayId;
      this.activeOverlayId = null;
      try {
        this.host.closeOverlay?.(id);
      } catch {
        // Overlay may already have closed.
      }
    }

    if (this.activeReqId > 0) {
      const reqId = this.activeReqId;
      this.activeReqId = 0;
      this.bridge.sendFrame({
        type: "request.cancel",
        lane: "lookup",
        request_id: reqId,
      });
    }

    this.activeMeta = null;
  }

  dispose(): void {
    this.cancelSettleTimer();
    this.dismiss("dispose");
  }

  private handleSettledSelection(pos: { x: number; y: number }): void {
    const f = this.host.focused();
    const norm = normalizeSelection(f?.selection);
    if (!f?.terminal || !norm) {
      this.dismissedSig = null;
      if (this.activeOverlayId) {
        this.dismiss("selection-cleared");
      }
      return;
    }

    const sig = selectionSignature(f.terminal, norm);
    if (this.activeMeta?.sig === sig && this.activeOverlayId) {
      return;
    }
    if (this.dismissedSig !== null && this.dismissedSig === sig) {
      return;
    }
    this.dismissedSig = null;

    const inCoachUi =
      this.bridge.isInputFocused() ||
      this.isPointInsideComposer(pos) ||
      this.isPointInsideOpenCard(pos);

    const paneInfo =
      this.host
        .panes()
        .find((p) => (f.pane !== null && p.pane === f.pane) || p.terminal === f.terminal) ??
      null;
    const agents = this.host.agents?.() ?? [];
    const extracted = fetchSelectionAndContext(this.host, f.terminal, norm);
    const skip = evaluateSkipRules(extracted, norm, {
      paused: this.bridge.isLookupPaused(),
      suppressedByFailure: this.suppressedByFailure,
      quotaCooldownActive: this.host.now() < this.quotaCooldownUntilMs,
      inCoachUi,
      config: this.config,
      paneInfo,
      agents,
      terminal: f.terminal,
      paneId: f.pane,
    });

    if (skip || !extracted) {
      if (this.activeOverlayId) {
        this.dismiss(`skip:${skip ?? "empty"}`);
      }
      return;
    }

    const viewport = this.host.viewportSize?.() ?? { width: 1280, height: 800 };
    const anchor = computeLookupAnchor(pos, norm, viewport, this.host.settings());

    this.openLookupCard({
      terminal: f.terminal,
      pane: f.pane,
      space: f.space,
      tab: f.tab,
      sig,
      norm,
      extracted,
      scrollSnap: paneInfo?.scroll ? { ...paneInfo.scroll } : null,
      anchor,
    });
  }

  private openLookupCard(meta: Omit<ActiveLookupMeta, "reqId">): void {
    // Always close the prior overlay and cancel any in-flight lookup before reopening
    // so the new OverlayKind::Window anchors at fresh `at: { x, y }`.
    this.dismiss("reopen");

    const reqId = this.bridge.nextRequestId();
    const authed = this.bridge.isAuthed();
    this.activeReqId = authed ? reqId : 0;
    this.activeMeta = { ...meta, reqId };
    this.lastSeenDismiss = this.host.shared?.(SHARED_LOOKUP_DISMISS) ?? 0;

    const initialState: LookupSharedState = {
      requestId: reqId,
      selection: meta.extracted.text,
      phase: authed ? "loading" : "error",
      warming: authed && this.bridge.isWarming(),
      kind: null,
      headword: "",
      ipa: "",
      pos: "",
      meaning: "",
      note: "",
      glosses: [],
      error: authed ? null : "Companion Daemon not connected.",
      flipped: meta.anchor.flipped,
      boxHeight: meta.anchor.boxHeight,
    };
    this.publishState(initialState);

    if (this.host.openOverlay) {
      this.activeOverlayId = this.host.openOverlay(meta.anchor.spec);
    }

    if (authed) {
      this.bridge.sendFrame({
        type: "lookup.request",
        request_id: reqId,
        selection: meta.extracted.text,
        context_before: meta.extracted.contextBefore,
        context_after: meta.extracted.contextAfter,
      });
    } else {
      this.scheduleTransientAutoDismiss();
    }

    this.startDismissalPoll();
  }

  private startDismissalPoll(): void {
    this.cancelPollTimer();
    if (!this.host.scheduleEvery) return;
    this.pollTimer = this.host.scheduleEvery(LOOKUP_POLL_MS, () => {
      this.pollDismissalConditions();
    });
  }

  private pollDismissalConditions(): void {
    if (!this.activeOverlayId || !this.activeMeta) {
      this.cancelPollTimer();
      return;
    }
    if (this.host.windowVisible && this.host.windowVisible() === false) {
      return;
    }

    // 0. Close × button clicked inside coach-lookup
    const dismissFlag = this.host.shared?.(SHARED_LOOKUP_DISMISS) ?? 0;
    if (dismissFlag !== this.lastSeenDismiss) {
      this.lastSeenDismiss = dismissFlag;
      this.dismissedSig = this.activeMeta.sig;
      this.dismiss("close-button");
      return;
    }

    const meta = this.activeMeta;
    const f = this.host.focused();

    // 1. Active Space / Tab / Pane / Terminal changed
    if (
      !f ||
      f.space !== meta.space ||
      f.tab !== meta.tab ||
      f.pane !== meta.pane ||
      f.terminal !== meta.terminal
    ) {
      this.dismiss("pane-or-tab-switch");
      return;
    }

    // 2. Selection cleared or mutated
    const norm = normalizeSelection(f.selection);
    if (!norm) {
      this.dismiss("selection-cleared");
      return;
    }
    if (selectionSignature(f.terminal, norm) !== meta.sig) {
      this.dismiss("selection-changed");
      return;
    }

    // 3. Scroll offset changed or alt-screen toggled
    const pane = this.host
      .panes()
      .find((p) => (meta.pane !== null && p.pane === meta.pane) || p.terminal === meta.terminal);
    const curScroll = pane?.scroll ?? null;

    if (meta.scrollSnap && curScroll) {
      if (
        curScroll.offset !== meta.scrollSnap.offset ||
        curScroll.from_bottom !== meta.scrollSnap.from_bottom ||
        curScroll.total !== meta.scrollSnap.total
      ) {
        this.dismiss("scroll-moved");
        return;
      }
    } else if (Boolean(meta.scrollSnap) !== Boolean(curScroll)) {
      this.dismiss("alt-screen-transition");
      return;
    }

    // 4. Underlying terminalRows() text at the anchored rows shifted
    const recheck = fetchSelectionAndContext(this.host, meta.terminal, meta.norm);
    if (!recheck || recheck.text !== meta.extracted.text) {
      this.dismiss("row-text-shifted");
      return;
    }
  }

  private handleLookupError(
    errorClass: ErrorClass,
    message: string,
    hint: string,
    cooldownMs?: number,
  ): void {
    switch (errorClass) {
      case "setup_required":
      case "auth_failed": {
        this.suppressForPersistentFailure(errorClass, message, hint);
        break;
      }
      case "quota_or_rate_limited": {
        const duration =
          typeof cooldownMs === "number" && cooldownMs > 0
            ? cooldownMs
            : LOOKUP_QUOTA_COOLDOWN_MS;
        this.quotaCooldownUntilMs = this.host.now() + duration;
        this.dismiss(errorClass);
        break;
      }
      case "transient_or_process_error": {
        if (this.sharedState) {
          this.publishState({
            ...this.sharedState,
            phase: "error",
            warming: false,
            error: message || "Selection Lookup failed.",
          });
          this.scheduleTransientAutoDismiss();
        }
        break;
      }
    }
  }

  private suppressForPersistentFailure(
    reason: "setup_required" | "auth_failed",
    message: string,
    hint: string,
  ): void {
    this.suppressedByFailure = true;
    this.dismiss(reason);
    if (!this.failureToastShown) {
      this.failureToastShown = true;
      this.host.notifyToast({
        title: "Selection Lookup paused",
        body: hint ? `${message} — ${hint}` : message,
        level: "warning",
        timeout: 5000,
      });
    }
  }

  private scheduleTransientAutoDismiss(): void {
    this.cancelTransientDismissTimer();
    this.transientDismissTimer = this.host.scheduleAfter(
      LOOKUP_TRANSIENT_DISMISS_MS,
      () => {
        this.transientDismissTimer = null;
        if (this.sharedState?.phase === "error") {
          this.dismiss("transient-error-timeout");
        }
      },
    );
  }

  private clearErrorSuppression(): void {
    this.suppressedByFailure = false;
    this.failureToastShown = false;
    this.quotaCooldownUntilMs = 0;
  }

  private publishState(next: LookupSharedState): void {
    this.sharedState = next;
    this.host.setShared?.(SHARED_LOOKUP_STATE, next);
  }

  private isPointInsideComposer(pos: { x: number; y: number }): boolean {
    const vp = this.host.viewportSize?.();
    if (!vp) return false;
    const composerH = this.bridge.getComposerBlockHeight();
    return composerH > 0 && pos.y >= vp.height - composerH;
  }

  private isPointInsideOpenCard(pos: { x: number; y: number }): boolean {
    if (!this.activeOverlayId || !this.activeMeta) return false;
    const a = this.activeMeta.anchor;
    return (
      pos.x >= a.x &&
      pos.x <= a.x + LOOKUP_MAX_W &&
      pos.y >= a.y &&
      pos.y <= a.y + LOOKUP_MAX_H
    );
  }

  private cancelSettleTimer(): void {
    if (this.settleTimer) {
      this.settleTimer.cancel();
      this.settleTimer = null;
    }
  }

  private cancelPollTimer(): void {
    if (this.pollTimer) {
      this.pollTimer.cancel();
      this.pollTimer = null;
    }
  }

  private cancelTransientDismissTimer(): void {
    if (this.transientDismissTimer) {
      this.transientDismissTimer.cancel();
      this.transientDismissTimer = null;
    }
  }
}
