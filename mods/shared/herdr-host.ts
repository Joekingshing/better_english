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

export interface FocusedPaneInfo {
  space: string;
  tab: string;
  pane: string | null;
  terminal: string | null;
}

export interface PaneSummary {
  pane: string;
  terminal: string | null;
  title: string;
  name: string | null;
  app: string | null;
  program?: { key?: string; name?: string } | null;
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
