export interface HostExecResult {
  code: number;
  stdout: string;
  stderr: string;
}

export interface HostWebSocket {
  read(): Promise<string | Uint8Array>;
  write(data: string): Promise<void>;
  close(): Promise<void>;
}

export interface HostTimer {
  cancel(): void;
}

export interface InstallBins {
  hostBin: string;
  wslBin: string | null;
}

export interface TerminalCell {
  row: number;
  col: number;
}

export interface TerminalSelection {
  start: TerminalCell;
  end: TerminalCell;
}

export interface PaneScroll {
  total: number;
  offset: number;
  len: number;
  from_bottom: number;
}

export interface TerminalRow {
  cells: { text: string; wide: boolean }[];
  wrapped: boolean;
}

export interface TerminalRowsSnapshot {
  total: number;
  rows: TerminalRow[];
}

export interface AgentSummary {
  address: string;
  pane: string;
  app: string | null;
}

export interface OverlayWindowSpec {
  mod: string;
  kind: "window";
  frame: "none";
  width: number;
  height?: number;
  at: { x: number; y: number };
}

export interface ViewportSize {
  width: number;
  height: number;
}

export interface WindowMouseUpEvent {
  position: { x: number; y: number };
  clickCount?: number;
}

export interface FocusedPaneInfo {
  space: string;
  tab: string;
  pane: string | null;
  terminal: string | null;
  selection?: TerminalSelection | null;
}

export interface PaneSummary {
  pane: string;
  terminal: string | null;
  title: string;
  name: string | null;
  app: string | null;
  program?: { key?: string; name?: string; agent?: boolean } | null;
  scroll?: PaneScroll | null;
}

export interface ToastNotification {
  title: string;
  body?: string;
  level?: "info" | "success" | "warning" | "error";
  timeout?: number;
}

/**
 * Narrow boundary wrapping Herdr / GPUI runtime calls so mod controllers can be
 * unit-tested headlessly (Seam 3) while live mods delegate directly to Herdr.
 */
export interface HerdrHost {
  checking(): boolean;
  now(): number;
  settings(): Record<string, unknown>;
  layout(): unknown;
  updates(): { app: { version: string } } | null;
  platform(): "macos" | "windows" | "linux";
  focused(): FocusedPaneInfo | null;
  panes(): PaneSummary[];
  readClipboard(): string | undefined;
  writeClipboard(text: string): void;
  notifyToast(n: ToastNotification): void;
  run(name: string, args?: Record<string, unknown>): void;
  exec(
    command: string,
    args?: string[],
    options?: { timeout?: number },
  ): Promise<HostExecResult>;
  connectWebSocket(url: string): Promise<HostWebSocket>;
  nextCommand(): Promise<string>;
  spawn(task: () => Promise<void>): void;
  scheduleAfter(ms: number, fn: () => void): HostTimer;
  notifyRender(): void;

  // Selection Lookup host capabilities (optional for backwards compatibility with minimal test doubles).
  agents?(): AgentSummary[];
  terminalRows?(
    terminal: string,
    from: number,
    count: number,
  ): TerminalRowsSnapshot | null;
  openOverlay?(spec: OverlayWindowSpec): string;
  closeOverlay?(id: string): void;
  shared?(key: string): unknown;
  setShared?(key: string, value: unknown): void;
  viewportSize?(): ViewportSize;
  windowVisible?(): boolean;
  scheduleEvery?(ms: number, fn: () => void): HostTimer;
}

export function resolveEnsureBinary(
  settings: Record<string, unknown>,
  bins: InstallBins,
): string {
  if (settings.wsl && bins.wslBin) {
    return bins.wslBin;
  }
  return bins.hostBin;
}
