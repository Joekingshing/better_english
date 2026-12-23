export const PROTOCOL_VERSION = 1 as const;
export const MIN_HERDR_VERSION = "0.1.21";
export const BLOCK_ID = "coach-composer";
export const RAIL_PX = 34;
export const DEFAULT_EXPANDED_PX = 216;
export const MIN_EXPANDED_PX = 120;

export const DOUBLE_ENTER_MS = 600;
export const FOCUS_HANDOFF_MS = 35;
export const PASTE_GAP_MS = 200;
export const CLIPBOARD_RESTORE_MS = 120;

export const LOOKUP_DEFAULT_SETTLE_MS = 250;
export const LOOKUP_DEFAULT_MAX_CHARS = 500;
export const LOOKUP_DEFAULT_MAX_LINES = 4;
export const LOOKUP_POLL_MS = 100;
export const LOOKUP_MAX_W = 360;
export const LOOKUP_MAX_H = 240;
export const LOOKUP_BODY_MAX_H = 192;
export const LOOKUP_TRANSIENT_DISMISS_MS = 3000;
export const LOOKUP_QUOTA_COOLDOWN_MS = 5 * 60 * 1000;

export const SHARED_LOOKUP_STATE = "herdr_coach.lookup.state";
export const SHARED_LOOKUP_DISMISS = "herdr_coach.lookup.dismiss";

export const DEFAULT_AVAILABLE_BACKENDS: readonly string[] = [
  "auto",
  "antigravity",
  "deepseek",
  "openai",
  "gemini",
  "ollama",
  "llama-server",
];

export interface LookupConfig {
  settle_ms: number;
  max_chars: number;
  max_lines: number;
  enable_non_agent_panes: boolean;
}

export const DEFAULT_LOOKUP_CONFIG: LookupConfig = {
  settle_ms: LOOKUP_DEFAULT_SETTLE_MS,
  max_chars: LOOKUP_DEFAULT_MAX_CHARS,
  max_lines: LOOKUP_DEFAULT_MAX_LINES,
  enable_non_agent_panes: true,
};

export type DaemonHealth = "ready" | "warming" | "warning" | "error";
export type RequestLane = "coach" | "lookup";
export type CoachStatus = "natural" | "rewrite" | "passthrough";
export type LookupKind = "word" | "phrase" | "sentence";
export type LookupTextField = "meaning" | "note";
export type ErrorClass =
  | "setup_required"
  | "auth_failed"
  | "quota_or_rate_limited"
  | "transient_or_process_error";

export interface LookupGloss {
  en: string;
  zh: string;
}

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
  available_backends?: string[];
  lookup_config?: LookupConfig | null;
}

export interface EnsureOutput {
  port: number;
  token: string;
  protocol_version: number;
}

export interface CoachChip {
  zh: string;
  en: string;
}

export interface RewriteSegment {
  text: string;
  changed: boolean;
}

export interface TimingMs {
  ttft: number;
  total: number;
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
    }
  | {
      type: "backend.switch";
      backend: string;
    }
  | {
      type: "coach.request";
      request_id: number;
      draft: string;
      bypass_cache?: boolean;
    }
  | {
      type: "lookup.request";
      request_id: number;
      selection: string;
      context_before: string;
      context_after: string;
      bypass_cache?: boolean;
    }
  | {
      type: "request.cancel";
      lane: RequestLane;
      request_id: number;
    }
  | {
      type: "provider.reset_circuit_breaker";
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
      available_backends?: string[];
      lookup_config?: LookupConfig | null;
    }
  | {
      type: "coach.status";
      request_id: number;
      status: CoachStatus;
    }
  | {
      type: "coach.rewrite_delta";
      request_id: number;
      delta: string;
    }
  | {
      type: "coach.chip";
      request_id: number;
      zh: string;
      en: string;
    }
  | {
      type: "coach.note";
      request_id: number;
      text: string;
    }
  | {
      type: "coach.done";
      request_id: number;
      status: CoachStatus;
      preview_rewrite: string;
      final_rewrite: string;
      rewrite_segments: RewriteSegment[];
      chips: CoachChip[];
      notes: string[];
      token_warnings: string[];
      cached: boolean;
      timing_ms: TimingMs;
    }
  | {
      type: "lookup.meta";
      request_id: number;
      kind: LookupKind;
      headword: string;
      ipa: string;
      pos: string;
    }
  | {
      type: "lookup.text_delta";
      request_id: number;
      field: LookupTextField;
      delta: string;
    }
  | {
      type: "lookup.gloss";
      request_id: number;
      en: string;
      zh: string;
    }
  | {
      type: "lookup.done";
      request_id: number;
      kind: LookupKind;
      headword: string;
      ipa: string;
      pos: string;
      meaning: string;
      note: string;
      glosses: LookupGloss[];
      cached: boolean;
      timing_ms: TimingMs;
    }
  | {
      type: "request.cancelled";
      lane: RequestLane;
      request_id: number;
    }
  | {
      type: "request.error";
      lane: RequestLane;
      request_id: number;
      error_class: ErrorClass;
      message: string;
      hint: string;
      retryable: boolean;
      cooldown_ms?: number;
    }
  | {
      type: "provider.circuit_breaker_reset";
      was_open: boolean;
    };

export interface LookupSharedState {
  requestId: number;
  selection: string;
  phase: "idle" | "loading" | "streaming" | "done" | "error";
  warming?: boolean;
  kind: LookupKind | null;
  headword: string;
  ipa: string;
  pos: string;
  meaning: string;
  note: string;
  glosses: LookupGloss[];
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
