import {
  resolveEnsureBinary,
  type HerdrHost,
  type HostTimer,
  type HostWebSocket,
  type InstallBins,
} from "../../shared/herdr-host";
import {
  BLOCK_ID,
  DEFAULT_EXPANDED_PX,
  MIN_EXPANDED_PX,
  MIN_HERDR_VERSION,
  PROTOCOL_VERSION,
  RAIL_PX,
  isVersionOlder,
  type ClientFrame,
  type DaemonHealth,
  type EnsureOutput,
  type ServerFrame,
} from "../../shared/protocol";

export interface ComposerCallbacks {
  onFocusInput?: () => void;
  onBlurInput?: () => void;
  onFocusTargetPane?: () => void;
}

export interface ComposerSnapshot {
  health: DaemonHealth;
  connected: boolean;
  backend: string;
  model: string;
  detail: string | null;
  badges: string[];
  lookupPaused: boolean;
  blockWidth: number;
  blockHeight: number;
  rememberedExpandedPx: number;
  collapsed: boolean;
  inputFocused: boolean;
  hotkeyHint: string;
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

export class CoachComposerController {
  private readonly host: HerdrHost;
  private readonly bins: InstallBins;
  private readonly callbacks: ComposerCallbacks;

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
  private daemonBadges: string[] = [];
  private herdrVersionBadge: string | null = null;
  private lookupPaused = false;

  private blockWidth = 900;
  private blockHeight = DEFAULT_EXPANDED_PX;
  private rememberedExpandedPx = DEFAULT_EXPANDED_PX;
  private inputFocused = false;
  private toggleArmedCollapse = false;

  private focusTimer: HostTimer | null = null;
  private selfHealTimer: HostTimer | null = null;

  constructor(
    host: HerdrHost,
    bins: InstallBins,
    callbacks: ComposerCallbacks = {},
  ) {
    this.host = host;
    this.bins = bins;
    this.callbacks = callbacks;
  }

  init(): void {
    if (this.host.checking()) return;

    this.checkHerdrVersion(MIN_HERDR_VERSION);
    this.listenCommands();
    this.host.spawn(() => this.bootDaemon());
  }

  async close(): Promise<void> {
    this.closing = true;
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

  setInputFocused(focused: boolean): void {
    this.inputFocused = focused;
    if (focused) {
      this.toggleArmedCollapse = false;
    }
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
        // Full backend switcher lands in Ticket #21.
        this.detail = "Switch Coach Backend via `herdr-coach use <name>`";
        this.host.notifyRender();
        break;
      default:
        break;
    }
  }

  toggleCollapse(): void {
    const curPx = this.currentBlockPx();
    if (curPx <= RAIL_PX + 10) {
      this.expand();
    } else if (!this.inputFocused && !this.toggleArmedCollapse) {
      this.toggleArmedCollapse = true;
      this.callbacks.onFocusInput?.();
      this.host.notifyRender();
    } else {
      this.collapse();
    }
  }

  expand(): void {
    this.toggleArmedCollapse = false;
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
    const curPx = this.currentBlockPx();
    if (curPx > RAIL_PX + 20) {
      this.rememberedExpandedPx = Math.max(MIN_EXPANDED_PX, Math.round(curPx));
    }
    this.callbacks.onBlurInput?.();
    this.host.run("layout.resize", { id: BLOCK_ID, px: RAIL_PX });
    this.blockHeight = RAIL_PX;
    this.callbacks.onFocusTargetPane?.();
    this.host.notifyRender();
  }

  toggleLookupPaused(): void {
    this.lookupPaused = !this.lookupPaused;
    this.sendFrame({
      type: "state.update",
      lookup_paused: this.lookupPaused,
    });
    this.host.notifyRender();
  }

  triggerReconnect(): void {
    this.selfHealAttempted = false;
    this.host.spawn(() => this.bootDaemon());
  }

  async bootDaemon(): Promise<void> {
    if (this.closing) return;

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
    const hotkeyHint = this.host.platform() === "macos" ? "⌘J" : "Ctrl+Shift+J";
    return {
      health: this.health,
      connected: this.wsAuthed,
      backend: this.backend,
      model: this.model,
      detail: this.detail,
      badges,
      lookupPaused: this.lookupPaused,
      blockWidth: this.blockWidth,
      blockHeight: this.blockHeight,
      rememberedExpandedPx: this.rememberedExpandedPx,
      collapsed: this.blockHeight <= RAIL_PX + 12,
      inputFocused: this.inputFocused,
      hotkeyHint,
    };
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
        this.lookupPaused = Boolean(frame.state?.lookup_paused);
        if (
          typeof frame.state?.expanded_height_px === "number" &&
          frame.state.expanded_height_px >= MIN_EXPANDED_PX
        ) {
          this.rememberedExpandedPx = frame.state.expanded_height_px;
        }
        if (frame.min_herdr_version) {
          this.checkHerdrVersion(frame.min_herdr_version);
        }
        this.applyStatus(frame.status);
        this.host.notifyRender();
        break;
      case "auth.error":
        this.wsAuthed = false;
        this.authRejected = true;
        this.selfHealAttempted = true;
        this.health = "error";
        this.detail =
          frame.code === "protocol_mismatch"
            ? frame.message || "Protocol mismatch — run herdr-coach sync"
            : frame.message || "Authentication failed";
        this.host.notifyRender();
        break;
      case "status.update":
        this.applyStatus(frame);
        this.host.notifyRender();
        break;
      default:
        break;
    }
  }

  private applyStatus(status: {
    health: DaemonHealth;
    backend: string;
    model: string;
    lookup_paused: boolean;
    badges?: string[];
    detail?: string | null;
  }): void {
    this.health = status.health;
    this.backend = status.backend || this.backend;
    this.model = status.model ?? "";
    this.lookupPaused = Boolean(status.lookup_paused);
    this.daemonBadges = Array.isArray(status.badges) ? [...status.badges] : [];
    this.detail = status.detail ?? null;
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
    if (this.focusTimer) {
      this.focusTimer.cancel();
      this.focusTimer = null;
    }
    if (this.selfHealTimer) {
      this.selfHealTimer.cancel();
      this.selfHealTimer = null;
    }
  }
}
