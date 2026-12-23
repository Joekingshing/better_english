export const PROTOCOL_VERSION = 1 as const;
export const MIN_HERDR_VERSION = "0.1.21";
export const BLOCK_ID = "coach-composer";
export const RAIL_PX = 34;
export const DEFAULT_EXPANDED_PX = 216;
export const MIN_EXPANDED_PX = 120;

export const SHARED_LOOKUP_STATE = "herdr_coach.lookup.state";
export const SHARED_LOOKUP_DISMISS = "herdr_coach.lookup.dismiss";

export type DaemonHealth = "ready" | "warming" | "warning" | "error";

export interface UiState {
  lookup_paused: boolean;
  expanded_height_px: number;
}

export interface DaemonStatus {
  health: DaemonHealth;
  backend: string;
  model: string;
  lookup_paused: boolean;
  lookup_suppressed_until_ms?: number | null;
  config_warning?: string | null;
  badges: string[];
  detail?: string | null;
}

export interface EnsureOutput {
  port: number;
  token: string;
  protocol_version: number;
}

export type ClientFrame =
  | {
      type: "auth";
      token: string;
      protocol_version: number;
      client: string;
    }
  | {
      type: "state.update";
      lookup_paused?: boolean;
      expanded_height_px?: number;
    };

export type ServerFrame =
  | {
      type: "auth.ok";
      protocol_version: number;
      daemon_version: string;
      min_herdr_version: string;
      state: UiState;
      status: DaemonStatus;
    }
  | {
      type: "auth.error";
      code: "invalid_token" | "protocol_mismatch";
      message: string;
    }
  | {
      type: "status.update";
      health: DaemonHealth;
      backend: string;
      model: string;
      lookup_paused: boolean;
      lookup_suppressed_until_ms?: number | null;
      config_warning?: string | null;
      badges: string[];
      detail?: string | null;
    };

export interface LookupSharedState {
  requestId: number;
  selection: string;
  phase: "idle" | "loading" | "streaming" | "done" | "error";
  kind: "word" | "phrase" | "sentence" | null;
  headword: string;
  ipa: string;
  pos: string;
  meaning: string;
  note: string;
  glosses: { en: string; zh: string }[];
  error: string | null;
  flipped: boolean;
  boxHeight: number;
}

export function isVersionOlder(current: string, minimum: string): boolean {
  const parse = (v: string): [number, number, number] | null => {
    const clean = v.trim().replace(/^v/i, "").split("-")[0];
    const parts = clean.split(".").map((n) => Number.parseInt(n, 10));
    if (parts.length < 3 || parts.some((n) => Number.isNaN(n))) return null;
    return [parts[0], parts[1], parts[2]];
  };
  const a = parse(current);
  const b = parse(minimum);
  if (!a || !b) return false;
  for (let i = 0; i < 3; i++) {
    if (a[i] !== b[i]) return a[i] < b[i];
  }
  return false;
}
