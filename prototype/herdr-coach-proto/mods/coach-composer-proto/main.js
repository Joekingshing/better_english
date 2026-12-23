// THROWAWAY PROTOTYPE — Ticket #9 (Prompt Coaching docked block + Selection Lookup coordinator)
// Validates fold-to-rail resize, Split vs Stacked layout, CJK IME Textarea, 2-beat keymap,
// stock-Herdr clipboard injection, auto-popup Selection Lookup, flip-above A vs B, and scroll polling.

import { View, div } from "gpui-kit";
import { v_flex, h_flex, TextareaState, Textarea } from "gpui-base";
import {
  checking,
  exec,
  run,
  theme,
  focused,
  panes,
  terminalRows,
  layout,
  settings,
  openOverlay,
  closeOverlay,
  shared,
  setShared,
  nextCommand,
  notify,
  window as herdrWindow,
} from "herdr";
import { WebSocket } from "websocket";
import { NODE_BIN, ENSURE_SCRIPT } from "./install.js";

const SPIN = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const BLOCK_ID = "coach-composer";
const RAIL_PX = 34;
const DEFAULT_EXPANDED_PX = 216;
const PASTE_GAP_MS = 200;
const DOUBLE_ENTER_MS = 600;
const LOOKUP_MAX_W = 360;
const LOOKUP_MAX_H = 240;
const SCROLL_POLL_MS = 100;

const SHARED_LOOKUP_STATE = "coach_proto.lookup.state";
const SHARED_LOOKUP_DISMISS = "coach_proto.lookup.dismiss";
const SHARED_LOOKUP_HEIGHT = "coach_proto.lookup.measured_h";

function findLayoutNode(node, id) {
  if (!node || typeof node !== "object") return null;
  if (node.id === id) return node;
  for (const child of node.children ?? []) {
    const found = findLayoutNode(child, id);
    if (found) return found;
  }
  return null;
}

function normSelection(sel) {
  if (!sel?.start || !sel?.end) return null;
  const { start, end } = sel;
  const forward = start.row < end.row || (start.row === end.row && start.col <= end.col);
  return {
    startRow: forward ? start.row : end.row,
    startCol: forward ? start.col : end.col,
    endRow: forward ? end.row : start.row,
    endCol: forward ? end.col : start.col,
    rawStart: start,
    rawEnd: end,
    forward,
  };
}

function selSignature(term, sel) {
  if (!term || !sel) return "";
  return `${term}:${sel.startRow},${sel.startCol}-${sel.endRow},${sel.endCol}`;
}

function rowToText(row, colFrom = 0, colTo = Infinity) {
  if (!row?.cells) return "";
  let col = 0;
  let out = "";
  for (const cell of row.cells) {
    const w = cell.wide ? 2 : 1;
    const cellEnd = col + w - 1;
    if (cellEnd >= colFrom && col <= colTo) {
      out += cell.text === "" ? " " : cell.text;
    }
    col += w;
    if (col > colTo) break;
  }
  return out.replace(/\s+$/, "");
}

function extractSelectionAndContext(terminal, norm) {
  const ctxPad = 6;
  const fromRow = Math.max(0, norm.startRow - ctxPad);
  const wantEnd = norm.endRow + ctxPad;
  const count = Math.min(128, Math.max(1, wantEnd - fromRow + 1));
  const snap = terminalRows(terminal, fromRow, count);
  if (!snap || !Array.isArray(snap.rows)) return null;

  const rowAt = (absRow) => snap.rows[absRow - fromRow] ?? null;

  // Extract selected text respecting wrapped rows
  let selected = "";
  for (let r = norm.startRow; r <= norm.endRow; r++) {
    const row = rowAt(r);
    if (!row) continue;
    const c0 = r === norm.startRow ? norm.startCol : 0;
    const c1 = r === norm.endRow ? norm.endCol : Infinity;
    const chunk = rowToText(row, c0, c1);
    selected += chunk;
    if (r < norm.endRow && !row.wrapped) selected += "\n";
  }

  // Context before (up to 6 rows / 600 chars, stop at blank line unless wrapped)
  let beforeParts = [];
  for (let r = norm.startRow; r >= fromRow; r--) {
    const row = rowAt(r);
    if (!row) break;
    const txt = r === norm.startRow ? rowToText(row, 0, Math.max(0, norm.startCol - 1)) : rowToText(row);
    if (r < norm.startRow && !txt.trim() && !row.wrapped) break;
    beforeParts.unshift(txt + (r < norm.startRow && !row.wrapped ? "\n" : ""));
  }
  let contextBefore = beforeParts.join("").trim();
  if (contextBefore.length > 600) contextBefore = contextBefore.slice(-600);

  // Context after (up to 6 rows / 600 chars)
  let afterParts = [];
  const lastFetched = fromRow + snap.rows.length - 1;
  for (let r = norm.endRow; r <= lastFetched; r++) {
    const row = rowAt(r);
    if (!row) break;
    const txt = r === norm.endRow ? rowToText(row, norm.endCol + 1, Infinity) : rowToText(row);
    if (r > norm.endRow && !txt.trim()) break;
    afterParts.push(txt + (r < lastFetched && !row.wrapped ? "\n" : ""));
  }
  let contextAfter = afterParts.join("").trim();
  if (contextAfter.length > 600) contextAfter = contextAfter.slice(0, 600);

  return {
    text: selected.trim(),
    contextBefore,
    contextAfter,
    totalRows: snap.total,
    rowSpan: norm.endRow - norm.startRow + 1,
  };
}

function evaluateSkipRules(extracted, norm, paneInfo, { paused, onlyAgents }) {
  if (paused) return "paused";
  if (onlyAgents && paneInfo && !paneInfo.program?.agent && !paneInfo.app) return "non-agent-pane";
  if (!extracted || !extracted.text) return "empty";
  const text = extracted.text;
  // Select-all detection
  if (norm.startRow === 0 && extracted.totalRows > 4 && norm.endRow >= extracted.totalRows - 2) {
    return "select-all";
  }
  if (text.length > 500) return `too-long (${text.length} chars)`;
  if (extracted.rowSpan > 4) return `too-many-lines (${extracted.rowSpan})`;
  // URL or path-like token without spaces
  if (!/\s/.test(text) && (/[\/\\]/.test(text) || /^https?:\/\//i.test(text))) {
    return "url-or-path";
  }
  // Pure hex hash (7+ chars with both hex & digits or 16+ hex)
  if (/^[0-9a-f]{7,}$/i.test(text) && (/\d/.test(text) || text.length >= 16)) {
    return "hex-hash";
  }
  // Must contain at least one English word (2+ ASCII letters)
  if (!/[A-Za-z]{2,}/.test(text)) return "no-english";
  return null;
}

function isTier1Local(draft) {
  const s = draft.trim();
  if (!s) return true;
  if (/^![\s\S]+/.test(s)) return true;
  if (/^\/[A-Za-z0-9_.:-]+(?:\s+[^\s]+)?$/.test(s) && !/[\u4e00-\u9fff]/.test(s) && s.split(/\s+/).length <= 2) return true;
  if (/^https?:\/\/\S+$/.test(s)) return true;
  if (/^(?:[A-Za-z]:\\|~\/|\/|\.\.?\/)\S+$/.test(s)) return true;
  if (/^```[\s\S]*```$/.test(s)) return true;
  return false;
}

function applyTrailingTriggerGuard(text) {
  // Ticket #7: trailing `/` or `@` can open Coding Agent completion popups before Enter
  if (/(?:^|\s)[\/@][^\s]*$/.test(text) && !text.endsWith(" ")) {
    return text + " ";
  }
  return text;
}

export default class CoachComposerProto extends View {
  init(_props, cx) {
    this.handle = cx.focus_handle();
    this.textarea = TextareaState.new({
      placeholder: "Write a prompt in English or 中英混写... (↵ Coach · ↵↵ Send · ⇧↵ Newline · ⌘↵ Send Raw)",
      rows: 4,
    });
    this.textarea.set_soft_wrap(true);
    this.textareaFocused = false;
    this.enterArmedUntil = 0;
    this.enterArmTask = null;

    // Context-scoped key bindings overriding gpui-base's Input Enter/Cmd-Enter/Tab
    // GPUI uses `>` for ancestor > descendant contexts (`&&` only matches the same element).
    // Leaves Shift+Enter untouched for multiline newlines and IME composition intact.
    cx.bind_keys([
      { keystroke: "enter", action: "coach-proto::enter", context: "CoachComposer > Input" },
      { keystroke: "cmd-enter", action: "coach-proto::send-raw", context: "CoachComposer > Input" },
      { keystroke: "tab", action: "coach-proto::apply-edit", context: "CoachHasRewrite > Input" },
    ]);
    this.blockSize = { width: 900, height: DEFAULT_EXPANDED_PX };
    this.rememberedExpandedPx = DEFAULT_EXPANDED_PX;
    this.isCollapsed = false;

    // Prototype debug drawer (hidden by default so main UI matches real product)
    this.flipStrategy = "A"; // "A" (frame:none bottom-anchored) | "B" (re-anchor on size change)
    this.settleMs = 250; // 150 | 250 | 400
    this.showProtoTools = false;
    this.showDiag = false;
    this.onlyAgents = false;

    // Daemon & WS state
    this.ws = null;
    this.wsAuthed = false;
    this.daemonHealth = "warming"; // "warming" | "ready" | "error"
    this.daemonMode = "live"; // "live" | "mock"
    this.daemonBackend = "antigravity · gemini-helium (low)";
    this.daemonError = null;
    this.lookupPaused = false;
    this.nextReqId = 1;

    // Last known terminal target (preserved even when composer has focus)
    this.lastTarget = null; // { pane, terminal, label, space, tab }

    // Prompt Coaching state
    this.draft = "";
    this.coachState = "idle"; // "idle" | "loading" | "streaming" | "ready" | "error"
    this.coachReqId = 0;
    this.coachForDraft = "";
    this.coachStatus = null; // "natural" | "rewrite" | "short_circuit"
    this.coachPreview = "";
    this.coachFinalRewrite = "";
    this.coachSegments = [];
    this.coachChips = [];
    this.coachNotes = [];
    this.coachWarnings = [];
    this.coachError = null;
    this.coachTiming = null; // { ttft, total, cached }

    // Selection Lookup coordinator state
    this.lookupOverlayId = null;
    this.lookupReqId = 0;
    this.lookupActiveMeta = null; // { terminal, pane, space, tab, sig, text, scrollSnap, anchor, flipped, topY, bottomY, x, lastMeasuredH }
    this.settleTask = null;
    this.scrollPollTask = null;
    this.lastSeenDismiss = shared(SHARED_LOOKUP_DISMISS) ?? 0;
    this.lastSeenMeasured = null;

    // Live Prototype Diagnostics telemetry (directly answers Ticket #9 questions)
    this.diag = {
      ensureMs: null,
      ensureReused: null,
      lastMouseUp: null, // { ts, pos, clicks, syncSel, firstSeenMs, textPreview, skip, placement, zoom, rowH }
      scrollDismissCount: 0,
      lastDismissReason: null,
      lastKeyEvent: null,
      lastInject: null, // { prevClipText, pastedLen, submitted, restored, elapsedMs, target }
      flipBReanchors: 0,
      settingsKeys: null,
    };

    this.textarea.on("change", (_e, cx) => {
      this.draft = this.textarea.value();
      this._disarmDoubleEnter();
      cx.notify();
    });
    this.textarea.on("focus", (_e, cx) => {
      this.textareaFocused = true;
      cx.notify();
    });
    this.textarea.on("blur", (_e, cx) => {
      this.textareaFocused = false;
      this._disarmDoubleEnter();
      cx.notify();
    });

    if (checking()) return;

    this._captureTarget();
    this._bootDaemon(cx);
    this._listenCommands(cx);
  }

  async close() {
    this._cancelTimers();
    if (this.lookupOverlayId) {
      try { closeOverlay(this.lookupOverlayId); } catch {}
      this.lookupOverlayId = null;
    }
    if (this.ws) {
      try { await this.ws.close(); } catch {}
      this.ws = null;
    }
  }

  _cancelTimers() {
    this._disarmDoubleEnter();
    if (this.settleTask) { try { this.settleTask.cancel(); } catch {} this.settleTask = null; }
    if (this.scrollPollTask) { try { this.scrollPollTask.cancel(); } catch {} this.scrollPollTask = null; }
  }

  _disarmDoubleEnter() {
    this.enterArmedUntil = 0;
    if (this.enterArmTask) { try { this.enterArmTask.cancel(); } catch {} this.enterArmTask = null; }
  }

  _listenCommands(cx) {
    cx.spawn(async (cx) => {
      for (;;) {
        const cmd = await nextCommand();
        if (cmd === "toggle") this.toggleCollapse(cx);
        else if (cmd === "focus") this.expandAndFocus(cx);
        else if (cmd === "toggle-lookup") this.toggleLookupPaused(cx);
        else if (cmd === "toggle-diag") { this.showDiag = !this.showDiag; cx.notify(); }
      }
    });
  }

  _bootDaemon(cx) {
    cx.spawn(async (cx) => {
      const t0 = Date.now();
      this.daemonHealth = "warming";
      this.daemonError = null;
      cx.notify();
      try {
        const res = await exec(NODE_BIN, [ENSURE_SCRIPT], { timeout: 8000 });
        if (res.code !== 0) throw new Error(res.stderr.trim() || `ensure exited ${res.code}`);
        const info = JSON.parse(res.stdout.trim());
        this.diag.ensureMs = Date.now() - t0;
        this.diag.ensureReused = Boolean(info.reused);

        const ws = await WebSocket.connect(`ws://127.0.0.1:${info.port}`);
        this.ws = ws;
        await ws.write(JSON.stringify({
          type: "auth",
          token: info.token,
          protocol_version: 1,
          client: "coach-composer-proto",
        }));

        cx.notify();
        this._readLoop(ws, cx);
      } catch (e) {
        this.daemonHealth = "error";
        this.daemonError = String(e?.message ?? e);
        cx.notify();
      }
    });
  }

  _readLoop(ws, cx) {
    cx.spawn(async (cx) => {
      try {
        for (;;) {
          const raw = await ws.read();
          const text = typeof raw === "string" ? raw : new TextDecoder().decode(raw);
          let msg;
          try { msg = JSON.parse(text); } catch { continue; }
          this._onWsMessage(msg, cx);
        }
      } catch (e) {
        if (this.ws === ws) {
          this.ws = null;
          this.wsAuthed = false;
          this.daemonHealth = "error";
          this.daemonError = "Daemon disconnected (click dot to reconnect)";
          cx.notify();
        }
      }
    });
  }

  _sendWs(obj, cx) {
    if (!this.ws || !this.wsAuthed) return false;
    cx.spawn(async () => {
      try { await this.ws?.write(JSON.stringify(obj)); } catch {}
    });
    return true;
  }

  _onWsMessage(msg, cx) {
    switch (msg.type) {
      case "auth.ok":
        this.wsAuthed = true;
        this.daemonHealth = "ready";
        this.daemonMode = msg.mode ?? "mock";
        cx.notify();
        return;
      case "status.update":
        this.daemonMode = msg.mode ?? this.daemonMode;
        this.daemonBackend = msg.backend ?? this.daemonBackend;
        this.daemonHealth = msg.health ?? "ready";
        this.daemonError = msg.error ?? null;
        this.lookupPaused = Boolean(msg.lookup_paused);
        cx.notify();
        return;
      default:
        break;
    }

    // Prompt Coaching frames (strictly filtered by active coachReqId)
    if (msg.request_id === this.coachReqId && msg.type?.startsWith("coach.")) {
      if (msg.type === "coach.status") {
        this.coachStatus = msg.status;
        this.coachState = "streaming";
      } else if (msg.type === "coach.rewrite_delta") {
        this.coachState = "streaming";
        this.coachPreview += msg.delta;
      } else if (msg.type === "coach.chip") {
        this.coachChips.push({ zh: msg.zh, en: msg.en });
      } else if (msg.type === "coach.note") {
        this.coachNotes.push(msg.text);
      } else if (msg.type === "coach.done") {
        if (msg.status === "short_circuit") {
          this.coachState = "idle";
          this.injectIntoTerminal(this.draft, true, cx);
          return;
        }
        this.coachState = "ready";
        this.coachStatus = msg.status;
        this.coachPreview = msg.preview_rewrite ?? this.coachPreview;
        this.coachFinalRewrite = msg.final_rewrite ?? this.draft;
        this.coachSegments = msg.rewrite_segments ?? [];
        this.coachChips = msg.chips ?? this.coachChips;
        this.coachNotes = msg.notes ?? this.coachNotes;
        this.coachWarnings = msg.token_warnings ?? [];
        this.coachTiming = { ttft: msg.ttft_ms, total: msg.elapsed_ms, cached: Boolean(msg.cached) };
      }
      cx.notify();
      return;
    }

    // Selection Lookup frames (strictly filtered by active lookupReqId, pushed to shared state)
    if (msg.request_id === this.lookupReqId && msg.type?.startsWith("lookup.")) {
      const cur = shared(SHARED_LOOKUP_STATE);
      if (!cur || cur.requestId !== this.lookupReqId) return;
      const next = { ...cur };
      if (msg.type === "lookup.meta") {
        next.phase = "streaming";
        next.kind = msg.kind;
        next.headword = msg.headword;
        next.ipa = msg.ipa;
        next.pos = msg.pos;
      } else if (msg.type === "lookup.text_delta") {
        next.phase = "streaming";
        if (msg.field === "meaning") next.meaning = (next.meaning ?? "") + msg.delta;
        if (msg.field === "note") next.note = (next.note ?? "") + msg.delta;
      } else if (msg.type === "lookup.gloss") {
        next.phase = "streaming";
        next.glosses = [...(next.glosses ?? []), { en: msg.en, zh: msg.zh }];
      } else if (msg.type === "lookup.done") {
        next.phase = "done";
        next.kind = msg.kind;
        next.headword = msg.headword;
        next.ipa = msg.ipa;
        next.pos = msg.pos;
        next.meaning = msg.meaning;
        next.note = msg.note;
        next.glosses = msg.glosses ?? [];
        next.timing = { ttft: msg.ttft_ms, total: msg.elapsed_ms, cached: Boolean(msg.cached) };
      }
      setShared(SHARED_LOOKUP_STATE, next);
      return;
    }

    if (msg.type === "request.error") {
      if (msg.request_id === this.coachReqId) {
        this.coachState = "error";
        this.coachError = `[${msg.error_class}] ${msg.message}`;
        cx.notify();
      } else if (msg.request_id === this.lookupReqId) {
        const cur = shared(SHARED_LOOKUP_STATE);
        if (cur && cur.requestId === this.lookupReqId) {
          setShared(SHARED_LOOKUP_STATE, { ...cur, phase: "error", error: `[${msg.error_class}] ${msg.message}` });
          // Transient lookup error auto-dismisses after 3s (ADR-0004)
          const errReq = this.lookupReqId;
          cx.timer.after(3000, (cx) => {
            if (this.lookupReqId === errReq && this.lookupOverlayId) {
              this.dismissLookup("error-timeout", cx);
            }
          });
        }
      }
    }
  }

  // ==========================================================================
  // Fold-to-Rail & Focus Management
  // ==========================================================================
  _currentBlockPx() {
    const node = findLayoutNode(layout(), BLOCK_ID);
    return node?.size?.px ?? this.blockSize.height;
  }

  toggleCollapse(cx) {
    const curPx = this._currentBlockPx();
    if (curPx <= RAIL_PX + 10) {
      this.expandAndFocus(cx);
    } else if (!this.textareaFocused) {
      this.textarea.focus();
      cx.notify();
    } else {
      this.collapseToRail(cx);
    }
  }

  expandAndFocus(cx) {
    const targetPx = Math.max(170, this.rememberedExpandedPx || DEFAULT_EXPANDED_PX);
    run("layout.resize", { id: BLOCK_ID, px: targetPx });
    this.isCollapsed = false;
    cx.timer.after(40, (cx) => {
      this.textarea.focus();
      cx.notify();
    });
    cx.notify();
  }

  collapseToRail(cx) {
    const curPx = this._currentBlockPx();
    if (curPx > RAIL_PX + 20) this.rememberedExpandedPx = curPx;
    this.textarea.blur();
    run("layout.resize", { id: BLOCK_ID, px: RAIL_PX });
    this.isCollapsed = true;
    this._focusTargetPane();
    cx.notify();
  }

  _focusTargetPane() {
    if (this.lastTarget?.pane) run("pane.focus", { pane: this.lastTarget.pane });
    else if (this.lastTarget?.terminal) run("pane.focus", { terminal: this.lastTarget.terminal });
  }

  _captureTarget() {
    const f = focused();
    if (!f?.terminal) return;
    const p = panes().find((x) => x.pane === f.pane || x.terminal === f.terminal);
    const prog = p?.program?.name || p?.app || f.terminal;
    const name = p?.name || p?.title || f.terminal;
    this.lastTarget = {
      pane: f.pane,
      terminal: f.terminal,
      space: f.space,
      tab: f.tab,
      label: `${prog} · ${String(name).slice(0, 22)}`,
    };
  }

  // ==========================================================================
  // Prompt Coaching Flow (Enter -> Coach, Double-Enter -> Accept & Send, Cmd+Enter -> Send Raw)
  // ==========================================================================
  isCoachFresh() {
    return this.coachState === "ready" && this.coachForDraft === this.draft && this.draft.trim().length > 0;
  }

  isEnterArmed() {
    return this.enterArmedUntil > Date.now() && this.isCoachFresh();
  }

  // Triggered by pressing plain Enter (via coach-proto::enter action)
  handleEnterKey(cx) {
    this.diag.lastKeyEvent = "action:coach-proto::enter";
    if (!this.draft.trim()) return;
    if (this.coachState === "loading" || this.coachState === "streaming") return;

    // Fresh coaching ready (rewrite OR natural): require Double-Enter to send
    if (this.isCoachFresh()) {
      if (this.isEnterArmed()) {
        this._disarmDoubleEnter();
        const toSend = this.coachStatus === "natural" ? this.draft : (this.coachFinalRewrite || this.draft);
        this.injectIntoTerminal(toSend, true, cx);
      } else {
        this._disarmDoubleEnter();
        this.enterArmedUntil = Date.now() + DOUBLE_ENTER_MS;
        this.enterArmTask = cx.timer.after(DOUBLE_ENTER_MS + 20, (cx) => {
          this._disarmDoubleEnter();
          cx.notify();
        });
        cx.notify();
      }
      return;
    }

    // Uncoached / dirty draft: 1x Enter -> Tier-1 short-circuit or Coach
    this._disarmDoubleEnter();
    if (isTier1Local(this.draft)) {
      this.injectIntoTerminal(this.draft, true, cx);
      return;
    }
    this.requestCoaching(false, cx);
  }

  // Triggered by clicking the primary footer button (single click sends immediately when ready)
  handlePrimaryButton(cx) {
    if (!this.draft.trim()) return;
    this._disarmDoubleEnter();
    if (this.isCoachFresh()) {
      const toSend = this.coachStatus === "natural" ? this.draft : (this.coachFinalRewrite || this.draft);
      this.injectIntoTerminal(toSend, true, cx);
      return;
    }
    if (isTier1Local(this.draft)) {
      this.injectIntoTerminal(this.draft, true, cx);
      return;
    }
    this.requestCoaching(false, cx);
  }

  requestCoaching(bypassCache, cx) {
    if (!this.draft.trim()) return;
    if (!this.wsAuthed) {
      this.coachState = "error";
      this.coachError = "Companion daemon not connected. Click status dot to reconnect, or use Send Raw (⌘⌥↵).";
      cx.notify();
      return;
    }
    const reqId = this.nextReqId++;
    this.coachReqId = reqId;
    this.coachForDraft = this.draft;
    this.coachState = "loading";
    this.coachStatus = null;
    this.coachPreview = "";
    this.coachFinalRewrite = "";
    this.coachSegments = [];
    this.coachChips = [];
    this.coachNotes = [];
    this.coachWarnings = [];
    this.coachError = null;
    this.coachTiming = null;
    cx.notify();

    this._sendWs({
      type: "coach.request",
      request_id: reqId,
      draft: this.draft,
      bypass_cache: bypassCache,
    }, cx);
  }

  cancelCoaching(cx) {
    if (this.coachState === "loading" || this.coachState === "streaming") {
      this._sendWs({ type: "request.cancel", lane: "coach", request_id: this.coachReqId }, cx);
      this.coachReqId = 0;
      this.coachState = "idle";
      cx.notify();
      return true;
    }
    return false;
  }

  applyToEdit(cx) {
    if (!this.isCoachFresh() || this.coachStatus !== "rewrite" || !this.coachFinalRewrite) return;
    this.textarea.set_value(this.coachFinalRewrite);
    this.draft = this.coachFinalRewrite;
    // Keep result visible as stale until re-coached or sent raw
    this.textarea.focus();
    cx.notify();
  }

  injectIntoTerminal(rawText, autoSubmit, cx) {
    if (!rawText) return;
    const target = this.lastTarget;
    if (!target?.terminal) {
      notify({ title: "Coach Proto", body: "Click a terminal pane first so Coach knows the target pane.", level: "warning", timeout: 2500 });
      return;
    }

    const started = Date.now();
    const text = applyTrailingTriggerGuard(rawText);
    const prevClip = cx.read_from_clipboard();
    cx.write_to_clipboard(text);

    // Clear draft & reset card (keeps panel expanded per Ticket #7: no per-turn bounce!)
    this.textarea.set_value("");
    this.draft = "";
    this.coachState = "idle";
    this.coachStatus = null;
    this.coachPreview = "";
    this.coachFinalRewrite = "";
    this.coachSegments = [];
    this.coachChips = [];
    this.coachNotes = [];
    this.coachWarnings = [];
    this.coachError = null;

    // Yield focus back to active Coding Agent pane
    this.textarea.blur();
    this._focusTargetPane();
    cx.notify();

    // Stock-Herdr bracketed paste + PASTE_GAP (200ms) + Enter + plain-text clipboard restore
    cx.timer.after(35, (cx) => {
      run("terminal.paste");
      if (autoSubmit) {
        cx.timer.after(PASTE_GAP_MS, (cx) => {
          run("terminal.send_key", { keys: "enter", terminal: target.terminal });
          cx.timer.after(120, (cx) => {
            if (prevClip !== undefined) cx.write_to_clipboard(prevClip);
            this.diag.lastInject = {
              prevClipWasText: prevClip !== undefined,
              pastedLen: text.length,
              submitted: true,
              restored: prevClip !== undefined,
              elapsedMs: Date.now() - started,
              target: target.label,
            };
            cx.notify();
          });
        });
      } else {
        cx.timer.after(140, (cx) => {
          if (prevClip !== undefined) cx.write_to_clipboard(prevClip);
          this.diag.lastInject = {
            prevClipWasText: prevClip !== undefined,
            pastedLen: text.length,
            submitted: false,
            restored: prevClip !== undefined,
            elapsedMs: Date.now() - started,
            target: target.label,
          };
          cx.notify();
        });
      }
    });
  }

  handleKeyDown(e, cx) {
    this.diag.lastKeyEvent = `${e.keystroke} (key=${e.key})`;
    if (e.key === "escape") {
      cx.stop_propagation();
      this._disarmDoubleEnter();
      if (!this.cancelCoaching(cx)) {
        this.textarea.blur();
        this._focusTargetPane();
        cx.notify();
      }
      return;
    }
    // Avoid triggering full mod re-renders on ordinary typing / IME keystrokes
    if (this.showDiag) cx.notify();
  }

  // ==========================================================================
  // Selection Lookup Auto-Popup Coordinator (mouse-up -> settle -> non-modal window)
  // ==========================================================================
  toggleLookupPaused(cx) {
    this.lookupPaused = !this.lookupPaused;
    if (this.lookupPaused) this.dismissLookup("paused", cx);
    this._sendWs({ type: "proto.set_paused", paused: this.lookupPaused }, cx);
    cx.notify();
  }

  onWindowMouseUp(e, cx) {
    const t0 = Date.now();
    const fNow = focused();
    const syncSel = Boolean(fNow?.selection);
    const s = settings() ?? {};
    this.diag.settingsKeys = {
      zoom: s.zoom,
      font_size: s.font_size,
      terminal_line_height: s.terminal_line_height,
      ui_font_size: s.ui_font_size,
    };

    // Cancel any previous pending settle timer (e.g. double-click -> triple-click)
    if (this.settleTask) {
      try { this.settleTask.cancel(); } catch {}
      this.settleTask = null;
    }

    const pos = e.position ?? { x: 100, y: 100 };
    const clicks = e.click_count ?? 1;

    // Probe selection availability immediately and 20ms later to measure mouse_up -> selection lag
    let firstSeenMs = syncSel ? 0 : null;
    if (!syncSel) {
      cx.timer.after(20, () => {
        if (firstSeenMs === null && focused()?.selection) firstSeenMs = Date.now() - t0;
      });
    }

    this.settleTask = cx.timer.after(this.settleMs, (cx) => {
      this.settleTask = null;
      const f = focused();
      const norm = normSelection(f?.selection);
      if (!f?.terminal || !norm) {
        if (this.lookupOverlayId) this.dismissLookup("selection-cleared", cx);
        return;
      }
      if (firstSeenMs === null) firstSeenMs = Date.now() - t0;

      const sig = selSignature(f.terminal, norm);
      // Already showing card for this exact selection
      if (this.lookupActiveMeta?.sig === sig && this.lookupOverlayId) return;

      const paneInfo = panes().find((p) => p.pane === f.pane || p.terminal === f.terminal) ?? null;
      const extracted = extractSelectionAndContext(f.terminal, norm);
      const skip = evaluateSkipRules(extracted, norm, paneInfo, {
        paused: this.lookupPaused,
        onlyAgents: this.onlyAgents,
      });

      const zoom = Number(s.zoom) || 1;
      const fontSize = Number(s.font_size) || 14;
      const lineHeightMul = Number(s.terminal_line_height) || 1;
      const rowH = Math.round(fontSize * lineHeightMul * 1.4 * zoom);

      if (skip) {
        this.diag.lastMouseUp = {
          ts: t0,
          pos: { x: Math.round(pos.x), y: Math.round(pos.y) },
          clicks,
          syncSel,
          firstSeenMs,
          textPreview: (extracted?.text ?? "").slice(0, 28),
          skip,
          placement: "skipped",
          zoom,
          rowH,
        };
        if (this.lookupOverlayId) this.dismissLookup(`skip:${skip}`, cx);
        cx.notify();
        return;
      }

      // Compute anchor position (window px)
      const vp = globalThis.window?.viewport_size?.() ?? { width: 1280, height: 800 };
      const rowSpan = norm.endRow - norm.startRow + 1;
      // If forward drag, mouse-up is on endRow (last row); if backward drag, on startRow (first row)
      const bottomY = norm.forward
        ? pos.y + Math.round(rowH * 0.65) + 4
        : pos.y + (rowSpan - 1) * rowH + Math.round(rowH * 0.65) + 4;
      const topY = norm.forward
        ? pos.y - (rowSpan - 1) * rowH - Math.round(rowH * 0.55)
        : pos.y - Math.round(rowH * 0.55);

      const spaceBelow = vp.height - bottomY - 8;
      const flipped = spaceBelow < LOOKUP_MAX_H && topY > 110;
      const clampedX = Math.max(8, Math.min(Math.round(pos.x), Math.max(8, Math.round(vp.width - LOOKUP_MAX_W - 8))));
      const initialBHeight = 96;
      const anchorY = flipped
        ? (this.flipStrategy === "A"
            ? Math.max(8, Math.round(topY - LOOKUP_MAX_H - 4))
            : Math.max(8, Math.round(topY - initialBHeight - 4)))
        : Math.max(8, Math.min(Math.round(bottomY), Math.max(8, Math.round(vp.height - LOOKUP_MAX_H - 8))));

      this.diag.lastMouseUp = {
        ts: t0,
        pos: { x: Math.round(pos.x), y: Math.round(pos.y) },
        clicks,
        syncSel,
        firstSeenMs,
        textPreview: extracted.text.slice(0, 28),
        skip: null,
        placement: flipped ? `flip-above (${this.flipStrategy})` : "below",
        zoom,
        rowH,
      };

      this._openLookupCard({
        terminal: f.terminal,
        pane: f.pane,
        space: f.space,
        tab: f.tab,
        sig,
        norm,
        extracted,
        scrollSnap: paneInfo?.scroll ? { ...paneInfo.scroll } : null,
        x: clampedX,
        y: anchorY,
        topY,
        bottomY,
        flipped,
      }, cx);
    });
  }

  _openLookupCard(meta, cx) {
    // Close any prior lookup card & cancel previous request
    if (this.lookupOverlayId) {
      try { closeOverlay(this.lookupOverlayId); } catch {}
      this.lookupOverlayId = null;
    }
    if (this.lookupReqId) {
      this._sendWs({ type: "request.cancel", lane: "lookup", request_id: this.lookupReqId }, cx);
    }

    const reqId = this.nextReqId++;
    this.lookupReqId = reqId;
    this.lookupActiveMeta = { ...meta, reqId, lastMeasuredH: 96 };

    setShared(SHARED_LOOKUP_STATE, {
      requestId: reqId,
      selection: meta.extracted.text,
      phase: this.wsAuthed ? "loading" : "error",
      error: this.wsAuthed ? null : "Daemon not connected",
      kind: null,
      headword: "",
      ipa: "",
      pos: "",
      meaning: "",
      note: "",
      glosses: [],
      timing: null,
      flipped: meta.flipped,
      flipStrategy: this.flipStrategy,
      boxHeight: LOOKUP_MAX_H,
    });

    const spec = {
      mod: "coach-lookup-proto",
      kind: "window",
      frame: "none",
      width: LOOKUP_MAX_W,
      at: { x: meta.x, y: meta.y },
    };
    if (meta.flipped && this.flipStrategy === "A") {
      spec.height = LOOKUP_MAX_H;
    }
    this.lookupOverlayId = openOverlay(spec);

    if (this.wsAuthed) {
      this._sendWs({
        type: "lookup.request",
        request_id: reqId,
        selection: meta.extracted.text,
        context_before: meta.extracted.contextBefore,
        context_after: meta.extracted.contextAfter,
      }, cx);
    }

    this._startScrollPoll(cx);
    cx.notify();
  }

  _startScrollPoll(cx) {
    if (this.scrollPollTask) { try { this.scrollPollTask.cancel(); } catch {} this.scrollPollTask = null; }
    this.scrollPollTask = cx.timer.every(SCROLL_POLL_MS, (cx) => {
      if (!this.lookupOverlayId || !this.lookupActiveMeta) {
        if (this.scrollPollTask) { try { this.scrollPollTask.cancel(); } catch {} this.scrollPollTask = null; }
        return;
      }
      if (herdrWindow()?.visible === false) return;

      // 0. Close button clicked in coach-lookup-proto
      const dismissFlag = shared(SHARED_LOOKUP_DISMISS) ?? 0;
      if (dismissFlag !== this.lastSeenDismiss) {
        this.lastSeenDismiss = dismissFlag;
        this.dismissLookup("close-button", cx);
        return;
      }

      const meta = this.lookupActiveMeta;
      const f = focused();
      // 1. Space / Tab / Pane / Terminal changed
      if (!f || f.space !== meta.space || f.tab !== meta.tab || f.terminal !== meta.terminal) {
        this.dismissLookup("pane-or-tab-switch", cx);
        return;
      }
      // 2. Selection cleared or changed
      const norm = normSelection(f.selection);
      if (!norm) {
        this.dismissLookup("selection-cleared", cx);
        return;
      }
      if (selSignature(f.terminal, norm) !== meta.sig) {
        this.dismissLookup("selection-changed", cx);
        return;
      }
      // 3. Scroll offset changed (normal screen)
      const p = panes().find((x) => x.pane === meta.pane || x.terminal === meta.terminal);
      const curScroll = p?.scroll ?? null;
      if (meta.scrollSnap && curScroll) {
        if (
          curScroll.offset !== meta.scrollSnap.offset ||
          curScroll.from_bottom !== meta.scrollSnap.from_bottom ||
          curScroll.total !== meta.scrollSnap.total
        ) {
          this.diag.scrollDismissCount++;
          this.dismissLookup("scroll-moved", cx);
          return;
        }
      } else if (Boolean(meta.scrollSnap) !== Boolean(curScroll)) {
        this.diag.scrollDismissCount++;
        this.dismissLookup("alt-screen-transition", cx);
        return;
      } else {
        // Alt-screen (scroll === null): verify text at selected rows hasn't shifted due to new output
        const recheck = extractSelectionAndContext(meta.terminal, meta.norm);
        if (!recheck || recheck.text !== meta.extracted.text) {
          this.diag.scrollDismissCount++;
          this.dismissLookup("alt-screen-output-moved", cx);
          return;
        }
      }

      // 4. Flip-Above Strategy B re-anchor test when card height grows while streaming
      if (meta.flipped && this.flipStrategy === "B") {
        const measured = shared(SHARED_LOOKUP_HEIGHT);
        if (measured && measured.reqId === meta.reqId && Math.abs(measured.h - meta.lastMeasuredH) >= 8) {
          meta.lastMeasuredH = measured.h;
          const nextY = Math.max(8, Math.round(meta.topY - Math.min(measured.h, LOOKUP_MAX_H) - 4));
          try { closeOverlay(this.lookupOverlayId); } catch {}
          this.lookupOverlayId = openOverlay({
            mod: "coach-lookup-proto",
            kind: "window",
            frame: "none",
            width: LOOKUP_MAX_W,
            at: { x: meta.x, y: nextY },
          });
          this.diag.flipBReanchors++;
          cx.notify();
        }
      }
    });
  }

  dismissLookup(reason, cx) {
    if (this.scrollPollTask) { try { this.scrollPollTask.cancel(); } catch {} this.scrollPollTask = null; }
    if (this.lookupOverlayId) {
      try { closeOverlay(this.lookupOverlayId); } catch {}
      this.lookupOverlayId = null;
    }
    if (this.lookupReqId) {
      this._sendWs({ type: "request.cancel", lane: "lookup", request_id: this.lookupReqId }, cx);
      this.lookupReqId = 0;
    }
    this.lookupActiveMeta = null;
    this.diag.lastDismissReason = reason;
    cx?.notify?.();
  }

  // ==========================================================================
  // UI Rendering
  // ==========================================================================
  pill(t, id, label, active, onClick, accentColor = null) {
    return div()
      .id(id)
      .px(7)
      .py(2)
      .rounded(5)
      .border_1()
      .border_color(active ? (accentColor || t.accent) : t.border)
      .bg(active ? t.raised : t.surface)
      .text_size(11)
      .text_color(active ? (accentColor || t.foreground) : t.muted)
      .cursor_pointer()
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .on_click(onClick)
      .child(label);
  }

  actionBtn(t, id, label, hint, primary, disabled, onClick) {
    return h_flex()
      .id(id)
      .px(9)
      .py(4)
      .gap(5)
      .items_center()
      .rounded(6)
      .border_1()
      .border_color(primary && !disabled ? t.solid : t.border)
      .bg(primary && !disabled ? t.solid : t.raised)
      .text_color(primary && !disabled ? t.solid_foreground : disabled ? t.dim : t.foreground)
      .text_size(11.5)
      .font_medium()
      .when(!disabled, (el) => el.cursor_pointer().hover((s) => s.opacity(0.86)).on_click(onClick))
      .when(disabled, (el) => el.opacity(0.5))
      .child(label)
      .when(Boolean(hint), (el) =>
        el.child(div().text_size(10.5).opacity(0.75).child(hint)),
      );
  }

  renderFeedbackCard(t, cx) {
    const fresh = this.isCoachFresh();
    const stale = this.coachState === "ready" && !fresh && this.draft.trim().length > 0;

    return v_flex()
      .id("coach-feedback-scroll")
      .flex_1()
      .flex_shrink(1)
      .min_h(0)
      .min_w(0)
      .p(8)
      .gap(6)
      .rounded(7)
      .border_1()
      .border_color(t.border)
      .bg(t.background)
      .overflow_y_scrollbar()
      // Idle empty state
      .when(this.coachState === "idle", (el) =>
        el.child(
          v_flex().gap(4)
            .child(div().text_size(12).text_color(t.muted).child("Press ↵ (Enter) once to Coach; press ↵↵ (double Enter) after coaching to Send."))
            .child(div().text_size(11).text_color(t.dim).child("· Pure natural English → ✓ Natural / Ready (↵↵ sends your prompt directly)"))
            .child(div().text_size(11).text_color(t.dim).child("· Mixed 中英 → single idiomatic rewrite + 中文 → English chips + 0–2 Chinese notes"))
            .child(div().text_size(11).text_color(t.dim).child("· ⌘↵ (Ctrl+Enter) sends raw draft directly · ⇧↵ inserts a newline")),
        ),
      )
      // Loading spinner
      .when(this.coachState === "loading", (el) =>
        el.child(
          h_flex().gap(8).items_center()
            .child(div().text_color(t.accent).frames(SPIN, 90).child(SPIN[0]))
            .child(div().text_size(12).text_color(t.foreground).child("Coaching..."))
            .child(div().text_size(11).text_color(t.dim).child("Esc to cancel")),
        ),
      )
      // Error state
      .when(this.coachState === "error", (el) =>
        el.child(
          v_flex().gap(6)
            .child(div().text_size(12).text_color(t.blocked).child(this.coachError || "Coaching failed"))
            .child(
              h_flex().gap(6)
                .child(this.pill(t, "coach-retry-err", "Retry", true, (_e, cx) => this.requestCoaching(true, cx)))
                .child(div().text_size(11).text_color(t.dim).child("Or press ⌘↵ to Send Raw directly.")),
            ),
        ),
      )
      // Streaming or Ready result
      .when(this.coachState === "streaming" || this.coachState === "ready", (el) =>
        el
          // Top status line
          .child(
            h_flex().gap(6).items_center().justify_between()
              .child(
                h_flex().gap(6).items_center()
                  .when(this.coachStatus === "natural", (e) =>
                    e.child(div().px(6).py(1).rounded(4).bg(t.raised).text_size(11.5).font_semibold().text_color(t.done).child("✓ Natural / Ready")),
                  )
                  .when(this.coachStatus !== "natural", (e) =>
                    e.child(div().text_size(11).font_semibold().text_color(t.accent).child(this.coachState === "streaming" ? "Idiomatic Rewrite (streaming…)" : "Idiomatic Rewrite")),
                  )
                  .when(stale, (e) =>
                    e.child(div().px(5).py(1).rounded(4).bg(t.raised).text_size(10.5).text_color(t.working).child("Stale — ↵ to re-coach")),
                  ),
              )
              .when(Boolean(this.coachTiming), (e) =>
                e.child(
                  div().text_size(10.5).text_color(t.dim)
                    .child(this.coachTiming.cached ? "cached · 2ms" : `TTFT ${this.coachTiming.ttft}ms · ${this.coachTiming.total}ms`),
                ),
              ),
          )
          // Rewrite text (with subtle changed-span highlight when done, or streaming text)
          .when(this.coachStatus !== "natural" && Boolean(this.coachPreview), (e) => {
            if (this.coachState === "ready" && this.coachSegments.length > 0 && this.coachSegments.some((s) => s.changed)) {
              return e.child(
                h_flex().flex_wrap().w_full().gap(0).text_size(12.5).line_height("18px")
                  .children(
                    this.coachSegments.map((seg) =>
                      div()
                        .text_color(seg.changed ? t.accent : t.foreground)
                        .when(seg.changed, (s) => s.font_semibold())
                        .child(seg.text),
                    ),
                  ),
              );
            }
            return e.child(
              div().w_full().whitespace_normal().text_size(12.5).line_height("18px").text_color(t.foreground).child(this.coachPreview),
            );
          })
          // Tier-2/Tier-3 amber warning banner
          .when(this.coachWarnings.length > 0, (e) =>
            e.child(
              v_flex().p(6).gap(2).rounded(5).border_1().border_color(t.working).bg(t.raised)
                .child(div().text_size(11).font_semibold().text_color(t.working).child("⚠ Token check — review (⇥ Edit) or Send Raw (⌘↵)"))
                .children(this.coachWarnings.map((w) => div().text_size(11).text_color(t.muted).child(`• ${w}`))),
            ),
          )
          // Inline Chinese -> English phrasing chips
          .when(this.coachChips.length > 0, (e) =>
            e.child(
              h_flex().flex_wrap().gap(5)
                .children(
                  this.coachChips.map((c) =>
                    h_flex().px(6).py(2).gap(4).rounded(5).border_1().border_color(t.border).bg(t.raised).text_size(11)
                      .child(div().text_color(t.muted).child(c.zh))
                      .child(div().text_color(t.dim).child("→"))
                      .child(div().text_color(t.accent).font_medium().child(c.en)),
                  ),
                ),
            ),
          )
          // 0-2 concise Chinese notes
          .when(this.coachNotes.length > 0, (e) =>
            e.child(
              v_flex().gap(2)
                .children(
                  this.coachNotes.map((n) =>
                    div().w_full().whitespace_normal().text_size(11.5).line_height("16px").text_color(t.muted).child(`• ${n}`),
                  ),
                ),
            ),
          ),
      );
  }

  renderDiagBar(t) {
    const m = this.diag.lastMouseUp;
    const inj = this.diag.lastInject;
    const sk = this.diag.settingsKeys;
    return v_flex()
      .flex_none()
      .px(10)
      .py(5)
      .gap(3)
      .border_t(1)
      .border_color(t.border)
      .bg(t.chrome)
      .text_size(10.5)
      .text_color(t.muted)
      .child(
        h_flex().flex_wrap().gap(10)
          .child(`ensure(): ${this.diag.ensureMs ?? "—"}ms (${this.diag.ensureReused ? "reused" : "spawned"})`)
          .child(`block: ${Math.round(this.blockSize.width)}×${Math.round(this.blockSize.height)}px`)
          .child(`settings: zoom=${sk?.zoom ?? "?"} font=${sk?.font_size ?? "?"} lh=${sk?.terminal_line_height ?? "?"}`)
          .child(`lastKey: ${this.diag.lastKeyEvent ?? "—"}`),
      )
      .child(
        h_flex().flex_wrap().gap(10)
          .child(
            m
              ? `mouseUp: (${m.pos.x},${m.pos.y}) clicks=${m.clicks} syncSel=${m.syncSel} firstSel=${m.firstSeenMs}ms rowH=${m.rowH}px → ${m.placement}${m.skip ? ` [${m.skip}]` : ""} "${m.textPreview}"`
              : "mouseUp: select English text in terminal to measure timing",
          )
          .child(`dismiss: ${this.diag.lastDismissReason ?? "—"} (scrollDismiss=${this.diag.scrollDismissCount}, flipBReanchors=${this.diag.flipBReanchors})`),
      )
      .when(Boolean(inj), (el) =>
        el.child(
          `inject: target=${inj.target} len=${inj.pastedLen} submit=${inj.submitted} clipWasText=${inj.prevClipWasText} restored=${inj.restored} total=${inj.elapsedMs}ms`,
        ),
      );
  }

  render(cx) {
    const t = theme();

    // Keep render() 100% pure (never call cx.notify / closeOverlay / ws.write during render!)
    if (!checking()) {
      this._captureTarget();
    }

    const collapsed = this.blockSize.height <= RAIL_PX + 12;
    const dotColor = this.daemonHealth === "ready" ? t.done : this.daemonHealth === "warming" ? t.working : t.blocked;

    // Collapsed ~34px rail
    if (collapsed) {
      return h_flex()
        .id("coach-root")
        .size_full()
        .px(10)
        .gap(8)
        .items_center()
        .justify_between()
        .bg(t.surface)
        .text_color(t.foreground)
        .on_size_change((sz, cx) => {
          if (Math.abs(sz.height - this.blockSize.height) > 2 || Math.abs(sz.width - this.blockSize.width) > 4) {
            this.blockSize = sz;
            cx.notify();
          }
        })
        .on_window_mouse_up("left", (e, cx) => this.onWindowMouseUp(e, cx))
        .child(
          h_flex().id("rail-expand").gap(8).items_center().cursor_pointer()
            .on_click((_e, cx) => this.expandAndFocus(cx))
            .child(div().text_size(11).text_color(t.muted).child("▴"))
            .child(div().text_size(12).font_medium().text_color(t.foreground).child("Prompt Coach"))
            .child(div().text_size(11).text_color(t.dim).child("⌘J · click to expand"))
            .when(Boolean(this.draft.trim()), (el) =>
              el.child(div().px(5).py(1).rounded(4).bg(t.raised).text_size(10.5).text_color(t.accent).child("unsent draft")),
            ),
        )
        .child(
          h_flex().gap(8).items_center()
            .when(Boolean(this.lastTarget), (el) =>
              el.child(div().text_size(11).text_color(t.dim).child(`→ ${this.lastTarget.label}`)),
            )
            .child(
              this.pill(
                t,
                "rail-lookup-toggle",
                this.lookupPaused ? "Lookup: PAUSED" : "Lookup: ON",
                !this.lookupPaused,
                (_e, cx) => this.toggleLookupPaused(cx),
                this.lookupPaused ? t.working : t.done,
              ),
            )
            .child(
              h_flex().id("rail-status").gap(5).items_center().cursor_pointer()
                .on_click((_e, cx) => { if (this.daemonHealth === "error") this._bootDaemon(cx); })
                .child(div().text_size(10).text_color(dotColor).child("●"))
                .child(div().text_size(11).text_color(t.muted).child(this.daemonBackend)),
            ),
        );
    }

    // Expanded docked block (~216px default, resizable via divider, Split layout locked)
    const fresh = this.isCoachFresh();
    const hasRewrite = fresh && this.coachStatus === "rewrite";
    const armed = this.isEnterArmed();
    const isShort = isTier1Local(this.draft);
    const primaryLabel = armed
      ? "Press ↵ again to Send"
      : fresh
        ? (this.coachStatus === "natural" ? "Send Natural" : "Accept & Send")
        : isShort && this.draft.trim()
          ? "Send Direct"
          : "Coach";
    const primaryHint = armed ? "↵" : fresh ? "↵↵" : "↵";
    const isBusy = this.coachState === "loading" || this.coachState === "streaming";

    const editorPane = v_flex()
      .flex_1()
      .flex_shrink(1)
      .min_h(0)
      .min_w(0)
      .when(hasRewrite, (el) => el.key_context("CoachHasRewrite"))
      .child(
        Textarea.new(this.textarea)
          .w_full()
          .flex_1()
          .min_h(56)
          .p(8)
          .rounded(7)
          .border_1()
          .border_color(this.textareaFocused ? t.accent : t.border)
          .bg(t.background)
          .text_color(t.foreground)
          .text_size(13),
      );

    return v_flex()
      .id("coach-root")
      .size_full()
      .key_context("CoachComposer")
      .track_focus(this.handle)
      .on_action("coach-proto::enter", (_e, cx) => this.handleEnterKey(cx))
      .on_action("coach-proto::send-raw", (_e, cx) => {
        this.diag.lastKeyEvent = "action:coach-proto::send-raw";
        this._disarmDoubleEnter();
        if (this.draft.trim()) this.injectIntoTerminal(this.draft, true, cx);
      })
      .on_action("coach-proto::apply-edit", (_e, cx) => {
        this.diag.lastKeyEvent = "action:coach-proto::apply-edit";
        this._disarmDoubleEnter();
        this.applyToEdit(cx);
      })
      .on_key_down((e, cx) => this.handleKeyDown(e, cx))
      .on_window_mouse_up("left", (e, cx) => this.onWindowMouseUp(e, cx))
      .on_size_change((sz, cx) => {
        if (Math.abs(sz.height - this.blockSize.height) > 2 || Math.abs(sz.width - this.blockSize.width) > 4) {
          this.blockSize = sz;
          if (sz.height > RAIL_PX + 24) this.rememberedExpandedPx = Math.round(sz.height);
          cx.notify();
        }
      })
      .bg(t.surface)
      .text_color(t.foreground)
      // Clean production-like header bar (prototype test knobs tucked under subtle Proto toggle)
      .child(
        h_flex().flex_none().h(30).px(10).gap(8).items_center().justify_between().border_b(1).border_color(t.border)
          .child(
            h_flex().gap(8).items_center()
              .child(
                h_flex().id("hdr-collapse").gap(5).items_center().cursor_pointer()
                  .on_click((_e, cx) => this.collapseToRail(cx))
                  .child(div().text_size(11).text_color(t.muted).child("▾"))
                  .child(div().text_size(12).font_semibold().text_color(t.foreground).child("Prompt Coach")),
              )
              .when(Boolean(this.lastTarget), (el) =>
                el.child(div().px(6).py(1).rounded(4).bg(t.raised).text_size(11).text_color(t.muted).child(`→ ${this.lastTarget.label}`)),
              )
              .child(
                h_flex().id("hdr-status").gap(4).items_center().cursor_pointer()
                  .on_click((_e, cx) => { if (this.daemonHealth === "error") this._bootDaemon(cx); })
                  .child(div().text_size(10).text_color(dotColor).child("●"))
                  .child(div().text_size(11).text_color(t.dim).child(this.daemonBackend)),
              ),
          )
          .child(
            h_flex().gap(5).items_center()
              .when(this.showProtoTools, (el) =>
                el
                  .child(
                    this.pill(
                      t,
                      "toggle-mode",
                      this.daemonMode === "live" ? "Live ACP" : "Mock",
                      this.daemonMode === "live",
                      (_e, cx) => {
                        const next = this.daemonMode === "live" ? "mock" : "live";
                        this._sendWs({ type: "proto.set_mode", mode: next }, cx);
                        cx.notify();
                      },
                    ),
                  )
                  .child(
                    this.pill(
                      t,
                      "toggle-flip",
                      `Flip-Above: ${this.flipStrategy}`,
                      false,
                      (_e, cx) => { this.flipStrategy = this.flipStrategy === "A" ? "B" : "A"; cx.notify(); },
                    ),
                  )
                  .child(
                    this.pill(
                      t,
                      "toggle-settle",
                      `Settle: ${this.settleMs}ms`,
                      false,
                      (_e, cx) => {
                        this.settleMs = this.settleMs === 250 ? 400 : this.settleMs === 400 ? 150 : 250;
                        cx.notify();
                      },
                    ),
                  )
                  .child(
                    this.pill(t, "toggle-diag", "Diag", this.showDiag, (_e, cx) => { this.showDiag = !this.showDiag; cx.notify(); }),
                  ),
              )
              .child(
                this.pill(
                  t,
                  "toggle-lookup",
                  this.lookupPaused ? "Lookup: PAUSED" : "Lookup: ON",
                  !this.lookupPaused,
                  (_e, cx) => this.toggleLookupPaused(cx),
                  this.lookupPaused ? t.working : t.done,
                ),
              )
              .child(
                this.pill(t, "toggle-proto", "Proto", this.showProtoTools, (_e, cx) => {
                  this.showProtoTools = !this.showProtoTools;
                  if (!this.showProtoTools) this.showDiag = false;
                  cx.notify();
                }),
              ),
          ),
      )
      // Body: Split (side-by-side)
      .child(
        h_flex()
          .flex_1()
          .flex_shrink(1)
          .min_h(0)
          .p(8)
          .gap(8)
          .child(editorPane)
          .child(this.renderFeedbackCard(t, cx)),
      )
      // Footer action bar
      .child(
        h_flex().flex_none().px(10).py(6).gap(6).items_center().justify_between().border_t(1).border_color(t.border)
          .child(
            h_flex().gap(6).items_center()
              .child(
                this.actionBtn(t, "btn-primary", primaryLabel, primaryHint, true, !this.draft.trim() || isBusy, (_e, cx) => this.handlePrimaryButton(cx)),
              )
              .when(hasRewrite, (el) =>
                el.child(this.actionBtn(t, "btn-apply", "Apply to Edit", "⇥", false, false, (_e, cx) => this.applyToEdit(cx))),
              )
              .child(
                this.actionBtn(t, "btn-raw", "Send Raw", "⌘↵", false, !this.draft.trim(), (_e, cx) => this.injectIntoTerminal(this.draft, true, cx)),
              )
              .when(fresh, (el) =>
                el.child(this.actionBtn(t, "btn-retry", "Re-coach", "", false, isBusy, (_e, cx) => this.requestCoaching(true, cx))),
              ),
          )
          .child(
            h_flex().gap(6).items_center()
              .when(isBusy, (el) =>
                el.child(this.actionBtn(t, "btn-cancel", "Cancel", "Esc", false, false, (_e, cx) => this.cancelCoaching(cx))),
              )
              .when(!isBusy, (el) =>
                el.child(div().text_size(11).text_color(t.dim).child("⇧↵: newline · Esc: back to terminal")),
              ),
          ),
      )
      .when(this.showDiag, (el) => el.child(this.renderDiagBar(t)));
  }
}
