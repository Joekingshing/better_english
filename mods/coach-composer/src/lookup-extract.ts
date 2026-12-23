import type {
  AgentSummary,
  HerdrHost,
  OverlayWindowSpec,
  PaneScroll,
  PaneSummary,
  TerminalRow,
  TerminalRowsSnapshot,
  TerminalSelection,
  ViewportSize,
} from "../../shared/herdr-host";
import {
  LOOKUP_DEFAULT_MAX_CHARS,
  LOOKUP_DEFAULT_MAX_LINES,
  LOOKUP_MAX_H,
  LOOKUP_MAX_W,
  type LookupConfig,
} from "../../shared/protocol";

export const LOOKUP_CONTEXT_ROWS = 6;
export const LOOKUP_CONTEXT_MAX_CHARS = 600;
export const LOOKUP_ANCHOR_GAP_PX = 4;
export const LOOKUP_VIEWPORT_MARGIN_PX = 8;

export interface NormalizedSelection {
  startRow: number;
  startCol: number;
  endRow: number;
  endCol: number;
  forward: boolean;
}

export interface ExtractedSelection {
  text: string;
  contextBefore: string;
  contextAfter: string;
  totalRows: number;
  rowSpan: number;
  logicalLines: number;
}

export interface LookupAnchor {
  x: number;
  y: number;
  topY: number;
  bottomY: number;
  flipped: boolean;
  boxHeight: number;
  spec: OverlayWindowSpec;
}

export interface SkipEvalContext {
  paused: boolean;
  suppressedByFailure: boolean;
  quotaCooldownActive: boolean;
  inCoachUi: boolean;
  config: LookupConfig;
  paneInfo: PaneSummary | null;
  agents: AgentSummary[];
  terminal: string;
  paneId: string | null;
}

export function normalizeSelection(
  sel: TerminalSelection | null | undefined,
): NormalizedSelection | null {
  if (!sel?.start || !sel?.end) return null;
  const { start, end } = sel;
  const forward =
    start.row < end.row || (start.row === end.row && start.col <= end.col);
  return {
    startRow: forward ? start.row : end.row,
    startCol: forward ? start.col : end.col,
    endRow: forward ? end.row : start.row,
    endCol: forward ? end.col : start.col,
    forward,
  };
}

export function selectionSignature(
  terminal: string | null,
  norm: NormalizedSelection | null,
): string {
  if (!terminal || !norm) return "";
  return `${terminal}:${norm.startRow},${norm.startCol}-${norm.endRow},${norm.endCol}`;
}

/**
 * Extracts text from a terminal row within `[colFrom, colTo]` (inclusive columns).
 * When `preserveWrappedTrailingSpace` is true and reading to the row end on a
 * soft-wrapped row, trailing unfilled cells (`""`) are stripped while explicit
 * space cells (`" "`) are kept so word-boundary wraps stitch cleanly.
 */
export function rowToText(
  row: TerminalRow | null | undefined,
  colFrom = 0,
  colTo = Infinity,
  preserveWrappedTrailingSpace = false,
): string {
  if (!row?.cells || colTo < colFrom) return "";

  const cells = row.cells;
  let lastNonEmptyIdx = cells.length - 1;
  while (lastNonEmptyIdx >= 0 && cells[lastNonEmptyIdx].text === "") {
    lastNonEmptyIdx--;
  }

  let col = 0;
  let out = "";
  const effectiveEndIdx =
    colTo === Infinity ? lastNonEmptyIdx : cells.length - 1;

  for (let i = 0; i <= effectiveEndIdx; i++) {
    const cell = cells[i];
    const w = cell.wide ? 2 : 1;
    const cellEnd = col + w - 1;
    if (cellEnd >= colFrom && col <= colTo) {
      out += cell.text === "" ? " " : cell.text;
    }
    col += w;
    if (col > colTo) break;
  }

  if (preserveWrappedTrailingSpace && row.wrapped && colTo === Infinity) {
    return out;
  }
  return out.replace(/\s+$/, "");
}

export function extractSelectionFromSnapshot(
  snap: TerminalRowsSnapshot,
  fromRow: number,
  norm: NormalizedSelection,
): ExtractedSelection | null {
  if (!snap || !Array.isArray(snap.rows)) return null;
  const rowAt = (absRow: number): TerminalRow | null =>
    snap.rows[absRow - fromRow] ?? null;

  let selected = "";
  let logicalLines = 1;
  for (let r = norm.startRow; r <= norm.endRow; r++) {
    const row = rowAt(r);
    if (!row) continue;
    const c0 = r === norm.startRow ? norm.startCol : 0;
    const c1 = r === norm.endRow ? norm.endCol : Infinity;
    const preserveWrapSpace = r < norm.endRow && row.wrapped;
    const chunk = rowToText(row, c0, c1, preserveWrapSpace);
    selected += chunk;
    if (r < norm.endRow && !row.wrapped) {
      selected += "\n";
      logicalLines++;
    }
  }

  // Context before: up to LOOKUP_CONTEXT_ROWS rows before startRow, stopping at unwrapped blank line.
  const beforeParts: string[] = [];
  for (let r = norm.startRow; r >= fromRow; r--) {
    const row = rowAt(r);
    if (!row) break;
    const txt =
      r === norm.startRow
        ? rowToText(row, 0, norm.startCol - 1, false)
        : rowToText(row, 0, Infinity, row.wrapped);
    if (r < norm.startRow && !txt.trim() && !row.wrapped) break;
    beforeParts.unshift(txt + (r < norm.startRow && !row.wrapped ? "\n" : ""));
  }
  let contextBefore = beforeParts.join("").trim();
  if (contextBefore.length > LOOKUP_CONTEXT_MAX_CHARS) {
    contextBefore = contextBefore.slice(-LOOKUP_CONTEXT_MAX_CHARS);
  }

  // Context after: up to LOOKUP_CONTEXT_ROWS rows after endRow, stopping at blank line.
  const afterParts: string[] = [];
  const lastFetched = fromRow + snap.rows.length - 1;
  for (let r = norm.endRow; r <= lastFetched; r++) {
    const row = rowAt(r);
    if (!row) break;
    const txt =
      r === norm.endRow
        ? rowToText(row, norm.endCol + 1, Infinity, row.wrapped)
        : rowToText(row, 0, Infinity, row.wrapped);
    if (r > norm.endRow && !txt.trim()) break;
    afterParts.push(txt + (r < lastFetched && !row.wrapped ? "\n" : ""));
  }
  let contextAfter = afterParts.join("").trim();
  if (contextAfter.length > LOOKUP_CONTEXT_MAX_CHARS) {
    contextAfter = contextAfter.slice(0, LOOKUP_CONTEXT_MAX_CHARS);
  }

  return {
    text: selected.trim(),
    contextBefore,
    contextAfter,
    totalRows: snap.total,
    rowSpan: norm.endRow - norm.startRow + 1,
    logicalLines,
  };
}

export function fetchSelectionAndContext(
  host: HerdrHost,
  terminal: string,
  norm: NormalizedSelection,
): ExtractedSelection | null {
  if (!host.terminalRows) return null;
  const fromRow = Math.max(0, norm.startRow - LOOKUP_CONTEXT_ROWS);
  const wantEnd = norm.endRow + LOOKUP_CONTEXT_ROWS;
  const count = Math.min(128, Math.max(1, wantEnd - fromRow + 1));
  const snap = host.terminalRows(terminal, fromRow, count);
  if (!snap) return null;
  return extractSelectionFromSnapshot(snap, fromRow, norm);
}

export function isCodingAgentPane(
  paneInfo: PaneSummary | null,
  agents: AgentSummary[],
  terminal: string,
  paneId: string | null,
): boolean {
  if (
    agents.some(
      (a) => a.address === terminal || (paneId !== null && a.pane === paneId),
    )
  ) {
    return true;
  }
  if (paneInfo?.program?.agent === true) return true;
  if (paneInfo?.app && paneInfo.app.trim().length > 0) return true;
  return false;
}

export function evaluateSkipRules(
  extracted: ExtractedSelection | null,
  norm: NormalizedSelection,
  ctx: SkipEvalContext,
): string | null {
  if (ctx.paused) return "paused";
  if (ctx.suppressedByFailure) return "backend-suppressed";
  if (ctx.quotaCooldownActive) return "quota-cooldown";
  if (ctx.inCoachUi) return "in-coach-ui";

  if (!ctx.config.enable_non_agent_panes) {
    if (!isCodingAgentPane(ctx.paneInfo, ctx.agents, ctx.terminal, ctx.paneId)) {
      return "non-agent-pane";
    }
  }

  if (!extracted || !extracted.text) return "empty";

  const text = extracted.text;
  const maxChars = ctx.config.max_chars || LOOKUP_DEFAULT_MAX_CHARS;
  const maxLines = ctx.config.max_lines || LOOKUP_DEFAULT_MAX_LINES;

  // Select-all detection (full buffer or full visible viewport)
  const scroll: PaneScroll | null = ctx.paneInfo?.scroll ?? null;
  const fullBufferSelectAll =
    norm.startRow === 0 &&
    extracted.totalRows > maxLines &&
    norm.endRow >= extracted.totalRows - 2;
  const viewportSelectAll =
    scroll !== null &&
    scroll.len > maxLines &&
    norm.startRow <= scroll.offset &&
    norm.endRow >= scroll.offset + scroll.len - 1;
  if (fullBufferSelectAll || viewportSelectAll) {
    return "select-all";
  }

  if (text.length > maxChars) return "too-long";
  if (extracted.logicalLines > maxLines) return "too-many-lines";

  // URL or path-like token (contains `/` or `\` with no whitespace)
  if (
    /^https?:\/\/\S+$/i.test(text) ||
    (!/\s/.test(text) && (text.includes("/") || text.includes("\\")))
  ) {
    return "url-or-path";
  }

  // Pure hex hash (git SHA / hex id; preserve pure alphabetic English words like "defaced")
  if (
    /^(?:0x)?[0-9a-f]{7,}$/i.test(text) &&
    (/\d/.test(text) || text.length >= 16)
  ) {
    return "hex-hash";
  }

  // Must contain at least one English alphabetic word (2+ ASCII letters)
  if (!/[A-Za-z]{2,}/.test(text)) {
    return "no-english";
  }

  return null;
}

/**
 * Computes non-modal OverlayKind::Window placement for Selection Lookup:
 * - Default below: `at: { x, y: lastRowBottomY + 4 }` when `viewport.height - (lastRowBottomY + 4) >= 240`.
 * - Flip-Above Strategy A: fixed `height: 240`, `at: { x, y: max(8, firstRowTopY - 4 - 240) }`
 *   so the bottom-aligned (`justify_end()`) card grows smoothly upward with zero vertical jitter.
 * - Always omits `key` so each selection opens at fresh coordinates.
 */
export function computeLookupAnchor(
  pos: { x: number; y: number },
  norm: NormalizedSelection,
  viewport: ViewportSize,
  settings: Record<string, unknown>,
): LookupAnchor {
  const zoom = Number(settings.zoom) || 1;
  const fontSize = Number(settings.font_size) || 14;
  const lineHeightMul = Number(settings.terminal_line_height) || 1;
  const rowHeight = Math.max(14, Math.round(fontSize * lineHeightMul * 1.4 * zoom));
  const rowSpan = norm.endRow - norm.startRow + 1;

  const halfRow = Math.round(rowHeight * 0.6);
  const lastRowBottomY = norm.forward
    ? pos.y + halfRow
    : pos.y + (rowSpan - 1) * rowHeight + halfRow;
  const firstRowTopY = norm.forward
    ? pos.y - (rowSpan - 1) * rowHeight - halfRow
    : pos.y - halfRow;

  const maxX = Math.max(
    LOOKUP_VIEWPORT_MARGIN_PX,
    Math.round(viewport.width - LOOKUP_MAX_W - LOOKUP_VIEWPORT_MARGIN_PX),
  );
  const x = Math.max(
    LOOKUP_VIEWPORT_MARGIN_PX,
    Math.min(Math.round(pos.x), maxX),
  );

  const belowY = Math.round(lastRowBottomY + LOOKUP_ANCHOR_GAP_PX);
  const spaceBelow = viewport.height - belowY;
  const flipped = spaceBelow < LOOKUP_MAX_H;

  const y = flipped
    ? Math.max(
        LOOKUP_VIEWPORT_MARGIN_PX,
        Math.round(firstRowTopY - LOOKUP_ANCHOR_GAP_PX - LOOKUP_MAX_H),
      )
    : Math.max(LOOKUP_VIEWPORT_MARGIN_PX, belowY);

  const spec: OverlayWindowSpec = {
    mod: "coach-lookup",
    kind: "window",
    frame: "none",
    width: LOOKUP_MAX_W,
    at: { x, y },
    ...(flipped ? { height: LOOKUP_MAX_H } : {}),
  };

  return {
    x,
    y,
    topY: firstRowTopY,
    bottomY: lastRowBottomY,
    flipped,
    boxHeight: LOOKUP_MAX_H,
    spec,
  };
}
