import {
  View,
  div,
  type AsyncContext,
  type Context,
  type Element,
  type FocusHandle,
} from "gpui-kit";
import { Textarea, TextareaState, h_flex, v_flex } from "gpui-base";
import {
  agents,
  checking,
  closeOverlay,
  exec,
  focused,
  layout,
  nextCommand,
  notify,
  openOverlay,
  panes,
  run,
  setShared,
  settings,
  shared,
  terminalRows,
  updates,
  window as herdrWindow,
} from "herdr";
import { WebSocket } from "websocket";
import { HOST_BIN, WSL_BIN } from "./install.js";
import type {
  AgentSummary,
  HerdrHost,
  HostTimer,
  HostWebSocket,
  OverlayWindowSpec,
  PaneSummary,
  TerminalRowsSnapshot,
  ViewportSize,
} from "../../shared/herdr-host";
import { herdrTheme, type HerdrThemeColors } from "../../shared/theme";
import { CoachComposerController, type ComposerSnapshot } from "./controller";
import {
  formatTokenWarningBanner,
  parsePreviewLines,
  type PreviewPiece,
} from "./protection";

const SPIN = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

function createLiveHerdrHost(cx: AsyncContext): HerdrHost {
  return {
    checking: () => checking(),
    now: () => Date.now(),
    settings: () => settings(),
    layout: () => layout(),
    updates: () => updates(),
    platform: () => herdrWindow()?.platform ?? "macos",
    focused: () => {
      const f = focused();
      if (!f) return null;
      return {
        space: f.space,
        tab: f.tab,
        pane: f.pane,
        terminal: f.terminal,
        selection: f.selection ?? null,
      };
    },
    panes: (): PaneSummary[] =>
      panes().map((p) => ({
        pane: p.pane,
        terminal: p.terminal,
        title: p.title,
        name: p.name,
        app: p.app,
        program: p.program
          ? { key: p.program.key, name: p.program.name, agent: p.program.agent }
          : null,
        scroll: p.scroll ?? null,
      })),
    agents: (): AgentSummary[] =>
      agents().map((a) => ({
        address: a.address,
        pane: a.pane,
        app: a.app,
      })),
    terminalRows: (
      terminal: string,
      from: number,
      count: number,
    ): TerminalRowsSnapshot | null => terminalRows(terminal, from, count),
    openOverlay: (spec: OverlayWindowSpec): string => openOverlay(spec),
    closeOverlay: (id: string): void => {
      closeOverlay(id);
    },
    shared: (key: string): unknown => shared(key),
    setShared: (key: string, value: unknown): void => {
      setShared(key, value);
    },
    viewportSize: (): ViewportSize => {
      if (
        typeof window !== "undefined" &&
        typeof window.viewport_size === "function"
      ) {
        return window.viewport_size();
      }
      return { width: 1280, height: 800 };
    },
    windowVisible: (): boolean => herdrWindow()?.visible ?? true,
    readClipboard: () => cx.read_from_clipboard(),
    writeClipboard: (text: string) => {
      cx.write_to_clipboard(text);
    },
    notifyToast: (n) => {
      notify(n);
    },
    run: (name, args) => {
      run(name, args);
    },
    exec: (command, args, options) => exec(command, args, options),
    connectWebSocket: async (url: string): Promise<HostWebSocket> => {
      const ws = await WebSocket.connect(url);
      return {
        read: () => ws.read(),
        write: (data: string) => ws.write(data),
        close: () => ws.close(),
      };
    },
    nextCommand: () => nextCommand(),
    spawn: (task) => {
      cx.spawn(async () => {
        await task();
      });
    },
    scheduleAfter: (ms: number, fn: () => void): HostTimer => {
      const task = cx.timer.after(ms, () => fn());
      return {
        cancel: () => {
          try {
            task.cancel();
          } catch {
            // Ignore already-settled task cancellation.
          }
        },
      };
    },
    scheduleEvery: (ms: number, fn: () => void): HostTimer => {
      const task = cx.timer.every(ms, () => fn());
      return {
        cancel: () => {
          try {
            task.cancel();
          } catch {
            // Ignore already-settled task cancellation.
          }
        },
      };
    },
    notifyRender: () => {
      cx.notify();
    },
  };
}

export default class CoachComposerView extends View {
  private handle!: FocusHandle;
  private textarea!: TextareaState;
  private controller!: CoachComposerController;

  init(_props: Record<string, unknown> | undefined, cx: AsyncContext): void {
    this.handle = cx.focus_handle();
    const isMac = (herdrWindow()?.platform ?? "macos") === "macos";

    this.textarea = TextareaState.new({
      placeholder: "Draft in English or 中英混写… (↵ Coach · ↵↵ Send · ⇧↵ Newline)",
      rows: 4,
    });
    this.textarea.set_soft_wrap(true);

    // Zero-fork GPUI keymap bindings: MUST use ancestor `>` descendant syntax (never `&&`)
    // and NEVER subscribe to `textarea.on("submit")` (which fires on Shift+Enter).
    cx.bind_keys([
      {
        keystroke: "enter",
        action: "coach::enter",
        context: "CoachComposer > Input",
      },
      {
        keystroke: isMac ? "cmd-enter" : "ctrl-enter",
        action: "coach::send-raw",
        context: "CoachComposer > Input",
      },
      {
        keystroke: "tab",
        action: "coach::apply-edit",
        context: "CoachHasRewrite > Input",
      },
    ]);

    const host = createLiveHerdrHost(cx);
    this.controller = new CoachComposerController(
      host,
      { hostBin: HOST_BIN, wslBin: WSL_BIN },
      {
        onFocusInput: () => {
          this.controller.syncFocusedTarget();
          this.textarea.focus();
        },
        onBlurInput: () => {
          this.textarea.blur();
        },
        onSetInputValue: (value: string) => {
          this.textarea.set_value(value);
        },
      },
    );

    this.textarea.on("change", () => {
      this.controller.onDraftChanged(this.textarea.value());
    });
    this.textarea.on("focus", (_e, innerCx) => {
      this.controller.setInputFocused(true);
      innerCx.notify();
    });
    this.textarea.on("blur", (_e, innerCx) => {
      this.controller.setInputFocused(false);
      innerCx.notify();
    });

    if (checking()) return;

    this.controller.init();
  }

  async close(): Promise<void> {
    await this.controller.close();
  }

  private actionButton(
    t: HerdrThemeColors,
    id: string,
    label: string,
    hint: string,
    primary: boolean,
    armed: boolean,
    disabled: boolean,
    onClick: () => void,
  ): Element {
    const borderColor = armed
      ? t.accent
      : primary && !disabled
        ? t.solid
        : t.border;
    const bgColor = armed
      ? t.accent
      : primary && !disabled
        ? t.solid
        : t.raised;
    const textColor = armed
      ? t.accent_foreground
      : primary && !disabled
        ? t.solid_foreground
        : disabled
          ? t.dim
          : t.foreground;

    return h_flex()
      .id(id)
      .px(9)
      .py(4)
      .gap(5)
      .items_center()
      .rounded(6)
      .border_1()
      .border_color(borderColor)
      .bg(bgColor)
      .text_color(textColor)
      .text_size(11.5)
      .font_medium()
      .when(!disabled, (el) =>
        el
          .cursor_pointer()
          .hover((s) => s.opacity(0.86))
          .on_click(() => onClick()),
      )
      .when(disabled, (el) => el.opacity(0.5))
      .child(label)
      .when(Boolean(hint), (el) =>
        el.child(div().text_size(10.5).opacity(0.78).child(hint)),
      );
  }

  private renderFeedbackCard(
    t: HerdrThemeColors,
    snap: ComposerSnapshot,
  ): Element {
    const hasChangedSegments =
      snap.coachPhase === "ready" &&
      snap.rewriteSegments.length > 0 &&
      snap.rewriteSegments.some((s) => s.changed);

    return v_flex()
      .id("coach-feedback-pane")
      .flex_1()
      .flex_shrink(1)
      .h_full()
      .min_w(0)
      .min_h(0)
      .p(10)
      .gap(6)
      .rounded(7)
      .border_1()
      .border_color(snap.enterArmed ? t.accent : t.border)
      .bg(t.background)
      .overflow_y_scroll()
      // Idle guidance state
      .when(snap.coachPhase === "idle", (el) =>
        el.child(
          v_flex()
            .gap(4)
            .child(
              div()
                .text_size(12)
                .font_medium()
                .text_color(t.muted)
                .child("Press ↵ to Coach · press ↵↵ after coaching to Accept & Send"),
            )
            .child(
              div()
                .text_size(11)
                .text_color(t.dim)
                .child("· Pure natural English → ✓ Natural / Ready (↵↵ sends your draft directly)"),
            )
            .child(
              div()
                .text_size(11)
                .text_color(t.dim)
                .child("· Mixed 中英 / Chinese → 1 idiomatic rewrite + 中文 → English chips + 0–2 notes"),
            )
            .child(
              div()
                .text_size(11)
                .text_color(t.dim)
                .child(`· ${snap.sendRawHint} sends raw draft directly · ⇧↵ inserts a newline`),
            ),
        ),
      )
      // Loading spinner
      .when(snap.coachPhase === "loading", (el) =>
        el.child(
          h_flex()
            .gap(8)
            .items_center()
            .child(div().text_color(t.accent).frames(SPIN, 90).child(SPIN[0]))
            .child(
              div()
                .text_size(12)
                .text_color(t.foreground)
                .child(
                  snap.health === "warming"
                    ? "Warming up Coach Backend…"
                    : "Coaching…",
                ),
            )
            .child(
              div()
                .text_size(11)
                .text_color(t.dim)
                .child("Esc to cancel"),
            ),
        ),
      )
      // Error state (Send Raw always works)
      .when(snap.coachPhase === "error", (el) =>
        el.child(
          v_flex()
            .gap(6)
            .child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(12)
                .font_medium()
                .text_color(t.blocked)
                .child(snap.coachError ?? "Prompt Coaching failed"),
            )
            .when(Boolean(snap.coachErrorHint), (inner) =>
              inner.child(
                div()
                  .w_full()
                  .whitespace_normal()
                  .text_size(11)
                  .text_color(t.muted)
                  .child(snap.coachErrorHint!),
              ),
            )
            .child(
              h_flex()
                .gap(8)
                .items_center()
                .child(
                  div()
                    .id("coach-retry-err")
                    .px(8)
                    .py(3)
                    .rounded(5)
                    .border_1()
                    .border_color(t.accent)
                    .bg(t.raised)
                    .text_size(11)
                    .text_color(t.foreground)
                    .cursor_pointer()
                    .hover((s) => s.bg(t.hover))
                    .on_click(() => this.controller.requestCoaching(true))
                    .child("Retry"),
                )
                .when(
                  snap.coachErrorClass === "quota_or_rate_limited" ||
                    snap.coachErrorClass === "setup_required",
                  (inner) =>
                    inner.child(
                      div()
                        .id("coach-switch-err")
                        .px(8)
                        .py(3)
                        .rounded(5)
                        .border_1()
                        .border_color(t.border)
                        .bg(t.raised)
                        .text_size(11)
                        .text_color(t.foreground)
                        .cursor_pointer()
                        .hover((s) => s.bg(t.hover))
                        .on_click(() => this.controller.openBackendPicker())
                        .child("Switch Backend"),
                    ),
                )
                .child(
                  div()
                    .text_size(11)
                    .text_color(t.dim)
                    .child(`Or press ${snap.sendRawHint} to Send Raw directly.`),
                ),
            ),
        ),
      )
      // Streaming or Ready feedback card (dimmed when stale)
      .when(snap.coachPhase === "streaming" || snap.coachPhase === "ready", (el) =>
        el
          .when(snap.coachStale, (s) => s.opacity(0.62))
          // Section 1: Status header & timing
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .justify_between()
              .child(
                h_flex()
                  .gap(6)
                  .items_center()
                  .when(snap.coachStatus === "natural", (e) =>
                    e.child(
                      div()
                        .px(6)
                        .py(1)
                        .rounded(4)
                        .bg(t.raised)
                        .text_size(11.5)
                        .font_semibold()
                        .text_color(t.ansi2)
                        .child("✓ Natural / Ready"),
                    ),
                  )
                  .when(snap.coachStatus !== "natural", (e) =>
                    e.child(
                      div()
                        .text_size(11)
                        .font_semibold()
                        .text_color(t.accent)
                        .child(
                          snap.coachPhase === "streaming"
                            ? "Idiomatic Rewrite (streaming…)"
                            : "Idiomatic Rewrite",
                        ),
                    ),
                  )
                  .when(snap.coachStale, (e) =>
                    e.child(
                      div()
                        .px(5)
                        .py(1)
                        .rounded(4)
                        .bg(t.raised)
                        .text_size(10.5)
                        .text_color(t.working)
                        .child("Stale — ↵ to re-coach"),
                    ),
                  )
                  .when(snap.enterArmed, (e) =>
                    e.child(
                      div()
                        .px(5)
                        .py(1)
                        .rounded(4)
                        .bg(t.raised)
                        .text_size(10.5)
                        .font_medium()
                        .text_color(t.accent)
                        .child("Press Enter again to send"),
                    ),
                  ),
              )
              .when(Boolean(snap.coachTiming), (e) =>
                e.child(
                  div()
                    .text_size(10.5)
                    .text_color(t.dim)
                    .child(
                      snap.coachCached
                        ? `cached · ${snap.coachTiming!.total}ms`
                        : `TTFT ${snap.coachTiming!.ttft}ms · ${snap.coachTiming!.total}ms`,
                    ),
                ),
              ),
          )
          // Rewrite body (renders compact Tier-2 pills and pure-English changed spans)
          .when(
            snap.coachStatus !== "natural" && Boolean(snap.previewRewrite),
            (e) => {
              const hasPills =
                snap.previewRewrite.includes("[code · ") ||
                snap.previewRewrite.includes("[trace · ");
              if (hasChangedSegments || hasPills) {
                const lines = parsePreviewLines(
                  snap.previewRewrite,
                  snap.rewriteSegments,
                  hasChangedSegments,
                );
                return e.child(
                  v_flex()
                    .w_full()
                    .gap(3)
                    .children(
                      lines.map((pieces) =>
                        h_flex()
                          .flex_wrap()
                          .items_center()
                          .w_full()
                          .gap(0)
                          .text_size(12.5)
                          .line_height("18px")
                          .children(
                            pieces.length > 0
                              ? pieces.map((p: PreviewPiece) =>
                                  p.kind === "pill"
                                    ? div()
                                        .px(5)
                                        .py(1)
                                        .mx(2)
                                        .rounded(4)
                                        .border_1()
                                        .border_color(t.border)
                                        .bg(t.raised)
                                        .text_size(11)
                                        .font_medium()
                                        .text_color(t.muted)
                                        .child(p.text)
                                    : div()
                                        .text_color(
                                          p.changed ? t.accent : t.foreground,
                                        )
                                        .when(p.changed, (s) =>
                                          s.font_semibold(),
                                        )
                                        .child(p.text),
                                )
                              : [div().h(6)],
                          ),
                      ),
                    ),
                );
              }
              return e.child(
                div()
                  .w_full()
                  .whitespace_normal()
                  .text_size(12.5)
                  .line_height("18px")
                  .text_color(t.foreground)
                  .child(snap.previewRewrite),
              );
            },
          )
          // Optional amber token_warnings banner (Tier-2 fallback / Tier-3 drift)
          .when(snap.tokenWarnings.length > 0, (e) =>
            e.child(
              v_flex()
                .p(6)
                .gap(2)
                .rounded(5)
                .border_1()
                .border_color(t.working)
                .bg(t.raised)
                .child(
                  div()
                    .text_size(11)
                    .font_semibold()
                    .text_color(t.working)
                    .child(formatTokenWarningBanner(snap.sendRawHint)),
                )
                .children(
                  snap.tokenWarnings.map((w) =>
                    div()
                      .w_full()
                      .whitespace_normal()
                      .text_size(11)
                      .text_color(t.muted)
                      .child(`• ${w}`),
                  ),
                ),
            ),
          )
          // Section 2: Inline 中文 -> English phrasing chips
          .when(snap.chips.length > 0, (e) =>
            e.child(
              h_flex()
                .flex_wrap()
                .gap(5)
                .children(
                  snap.chips.map((chip) =>
                    h_flex()
                      .px(6)
                      .py(2)
                      .gap(4)
                      .rounded(5)
                      .border_1()
                      .border_color(t.border)
                      .bg(t.raised)
                      .text_size(11)
                      .child(div().text_color(t.muted).child(chip.zh))
                      .child(div().text_color(t.dim).child("→"))
                      .child(
                        div()
                          .text_color(t.accent)
                          .font_medium()
                          .child(chip.en),
                      ),
                  ),
                ),
            ),
          )
          // Section 3: 0-2 concise Chinese notes
          .when(snap.notes.length > 0, (e) =>
            e.child(
              v_flex()
                .gap(2)
                .children(
                  snap.notes.map((note) =>
                    div()
                      .w_full()
                      .whitespace_normal()
                      .text_size(11.5)
                      .line_height("16px")
                      .text_color(t.muted)
                      .child(`• ${note}`),
                  ),
                ),
            ),
          ),
      );
  }

  render(_cx: Context): Element {
    // Pure render(): never call cx.notify(), closeOverlay(), or ws.write() here.
    if (!checking()) {
      this.controller.syncFocusedTarget();
    }

    const t = herdrTheme();
    const snap = this.controller.getSnapshot();
    const dotColor =
      snap.health === "ready"
        ? t.ansi2
        : snap.health === "warming" || snap.health === "warning"
          ? t.working
          : t.blocked;
    const statusLabel = snap.model
      ? `${snap.backend} · ${snap.model}`
      : snap.backend;

    if (snap.collapsed) {
      return h_flex()
        .id("coach-composer-rail")
        .size_full()
        .px(10)
        .gap(8)
        .items_center()
        .justify_between()
        .bg(t.surface)
        .text_color(t.foreground)
        .on_size_change((sz) => {
          this.controller.onBlockResized(sz.width, sz.height);
        })
        .on_window_mouse_up("left", (e) => {
          this.controller.onWindowMouseUp({
            position: e.position,
            clickCount: e.click_count,
          });
        })
        .child(
          h_flex()
            .id("coach-rail-expand")
            .gap(8)
            .items_center()
            .cursor_pointer()
            .on_click(() => {
              this.controller.syncFocusedTarget();
              this.controller.expand();
            })
            .child(div().text_size(11).text_color(t.muted).child("▴"))
            .child(
              div()
                .text_size(12)
                .font_medium()
                .text_color(t.foreground)
                .child("Prompt Coach"),
            )
            .child(
              div()
                .text_size(11)
                .text_color(t.dim)
                .child(`${snap.hotkeyHint} · expand`),
            )
            .when(Boolean(snap.draft.trim()), (el) =>
              el.child(
                div()
                  .px(5)
                  .py(1)
                  .rounded(4)
                  .bg(t.raised)
                  .text_size(10.5)
                  .text_color(t.accent)
                  .child("unsent draft"),
              ),
            )
            .children(
              snap.badges.map((badge, idx) =>
                div()
                  .id(`coach-rail-badge-${idx}`)
                  .px(5)
                  .py(1)
                  .rounded(4)
                  .bg(t.raised)
                  .text_size(10.5)
                  .text_color(t.working)
                  .child(badge),
              ),
            ),
        )
        .child(
          h_flex()
            .gap(8)
            .items_center()
            .when(Boolean(snap.targetLabel), (el) =>
              el.child(
                div()
                  .text_size(11)
                  .text_color(t.dim)
                  .child(`→ ${snap.targetLabel!}`),
              ),
            )
            .child(
              div()
                .id("coach-rail-lookup")
                .px(6)
                .py(2)
                .rounded(5)
                .border_1()
                .border_color(snap.lookupPaused ? t.working : t.border)
                .bg(t.raised)
                .text_size(11)
                .text_color(snap.lookupPaused ? t.working : t.muted)
                .cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click(() => this.controller.toggleLookupPaused())
                .child(snap.lookupPaused ? "Lookup: Paused" : "Lookup: On"),
            )
            .child(
              h_flex()
                .id("coach-rail-status")
                .gap(5)
                .items_center()
                .cursor_pointer()
                .on_click(() => {
                  if (!snap.connected && snap.health === "error") {
                    this.controller.triggerReconnect();
                  } else {
                    this.controller.openBackendPicker();
                  }
                })
                .child(div().size(7).rounded(4).flex_none().bg(dotColor))
                .child(
                  div()
                    .text_size(11)
                    .text_color(
                      snap.health === "warning" ? t.working : t.muted,
                    )
                    .child(snap.detail ?? statusLabel),
                ),
            ),
        );
    }

    const isBusy =
      snap.coachPhase === "loading" || snap.coachPhase === "streaming";
    const hasDraft = snap.draft.trim().length > 0;

    return v_flex()
      .id("coach-composer-root")
      .size_full()
      .key_context("CoachComposer")
      .track_focus(this.handle)
      .on_action("coach::enter", () => this.controller.handleEnter())
      .on_action("coach::send-raw", () => this.controller.handleSendRaw())
      .on_action("coach::apply-edit", () => this.controller.handleApplyToEdit())
      .on_key_down((e, innerCx) => {
        if (e.key === "escape") {
          innerCx.stop_propagation();
          this.controller.handleEscape();
        }
      })
      .bg(t.surface)
      .text_color(t.foreground)
      .on_size_change((sz) => {
        this.controller.onBlockResized(sz.width, sz.height);
      })
      .on_window_mouse_up("left", (e) => {
        this.controller.onWindowMouseUp({
          position: e.position,
          clickCount: e.click_count,
        });
      })
      // Header bar
      .child(
        h_flex()
          .flex_none()
          .h(30)
          .px(10)
          .gap(8)
          .items_center()
          .justify_between()
          .border_b(1)
          .border_color(t.border)
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(
                h_flex()
                  .id("coach-hdr-collapse")
                  .gap(5)
                  .items_center()
                  .cursor_pointer()
                  .on_click(() => this.controller.collapse())
                  .child(div().text_size(11).text_color(t.muted).child("▾"))
                  .child(
                    div()
                      .text_size(12)
                      .font_semibold()
                      .text_color(t.foreground)
                      .child("Prompt Coach"),
                  ),
              )
              .when(Boolean(snap.targetLabel), (el) =>
                el.child(
                  div()
                    .id("coach-hdr-target")
                    .px(6)
                    .py(1)
                    .rounded(4)
                    .bg(t.raised)
                    .text_size(11)
                    .text_color(t.muted)
                    .child(`→ ${snap.targetLabel!}`),
                ),
              )
              .child(
                h_flex()
                  .id("coach-hdr-status")
                  .gap(5)
                  .items_center()
                  .cursor_pointer()
                  .on_click(() => {
                    if (!snap.connected && snap.health === "error") {
                      this.controller.triggerReconnect();
                    } else {
                      this.controller.toggleBackendPicker();
                    }
                  })
                  .child(div().size(7).rounded(4).flex_none().bg(dotColor))
                  .child(
                    div()
                      .text_size(11)
                      .text_color(
                        snap.health === "warning" ? t.working : t.muted,
                      )
                      .child(snap.detail ?? statusLabel),
                  ),
              )
              .children(
                snap.badges.map((badge, idx) =>
                  div()
                    .id(`coach-hdr-badge-${idx}`)
                    .px(5)
                    .py(1)
                    .rounded(4)
                    .bg(t.raised)
                    .text_size(10.5)
                    .text_color(t.working)
                    .child(badge),
                ),
              ),
          )
          .child(
            div()
              .id("coach-hdr-lookup")
              .px(6)
              .py(2)
              .rounded(5)
              .border_1()
              .border_color(snap.lookupPaused ? t.working : t.border)
              .bg(t.raised)
              .text_size(11)
              .text_color(snap.lookupPaused ? t.working : t.muted)
              .cursor_pointer()
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_click(() => this.controller.toggleLookupPaused())
              .child(snap.lookupPaused ? "Lookup: Paused" : "Lookup: On"),
          ),
      )
      // Inline Switch Coach Backend picker (opened via Command Palette or status click)
      .when(snap.backendPickerOpen, (el) =>
        el.child(
          h_flex()
            .id("coach-backend-picker")
            .flex_none()
            .px(10)
            .py(5)
            .gap(6)
            .flex_wrap()
            .items_center()
            .justify_between()
            .border_b(1)
            .border_color(t.border)
            .bg(t.raised)
            .child(
              h_flex()
                .gap(5)
                .flex_wrap()
                .items_center()
                .child(
                  div()
                    .text_size(11)
                    .font_medium()
                    .text_color(t.muted)
                    .child("Switch Coach Backend:"),
                )
                .children(
                  snap.availableBackends.map((name) => {
                    const active = name === snap.backend;
                    return div()
                      .id(`coach-backend-opt-${name}`)
                      .px(7)
                      .py(2)
                      .rounded(5)
                      .border_1()
                      .border_color(active ? t.accent : t.border)
                      .bg(active ? t.selected : t.surface)
                      .text_size(11)
                      .text_color(active ? t.accent : t.foreground)
                      .when(active, (s) => s.font_semibold())
                      .cursor_pointer()
                      .hover((s) => s.bg(t.hover))
                      .on_click(() => this.controller.selectBackend(name))
                      .child(active ? `✓ ${name}` : name);
                  }),
                ),
            )
            .child(
              div()
                .id("coach-backend-picker-close")
                .px(5)
                .py(1)
                .rounded(4)
                .text_size(11)
                .text_color(t.muted)
                .cursor_pointer()
                .hover((s) => s.bg(t.hover).text_color(t.foreground))
                .on_click(() => this.controller.closeBackendPicker())
                .child("×"),
            ),
        ),
      )
      // Fixed side-by-side Split body
      .child(
        h_flex()
          .id("coach-split-body")
          .flex_1()
          .min_h(0)
          .p(8)
          .gap(8)
          .items_stretch()
          .child(
            v_flex()
              .id("coach-draft-pane")
              .flex_1()
              .flex_shrink(1)
              .h_full()
              .min_w(0)
              .min_h(0)
              .when(snap.hasRewrite, (el) => el.key_context("CoachHasRewrite"))
              .child(
                Textarea.new(this.textarea)
                  .w_full()
                  .flex_1()
                  .min_h(56)
                  .p(8)
                  .rounded(7)
                  .border_1()
                  .border_color(snap.inputFocused ? t.accent : t.border)
                  .bg(t.background)
                  .text_color(t.foreground)
                  .text_size(13),
              ),
          )
          .child(this.renderFeedbackCard(t, snap)),
      )
      // Footer action bar (explicitly omits Inject Only)
      .child(
        h_flex()
          .id("coach-footer")
          .flex_none()
          .px(10)
          .py(6)
          .gap(6)
          .items_center()
          .justify_between()
          .border_t(1)
          .border_color(t.border)
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .child(
                this.actionButton(
                  t,
                  "coach-btn-primary",
                  snap.primaryLabel,
                  snap.primaryHint,
                  true,
                  snap.enterArmed,
                  !hasDraft || isBusy,
                  () => this.controller.handlePrimaryAction(),
                ),
              )
              .when(snap.hasRewrite, (el) =>
                el.child(
                  this.actionButton(
                    t,
                    "coach-btn-apply",
                    "Apply to Edit",
                    "⇥",
                    false,
                    false,
                    false,
                    () => this.controller.handleApplyToEdit(),
                  ),
                ),
              )
              .child(
                this.actionButton(
                  t,
                  "coach-btn-raw",
                  "Send Raw",
                  snap.sendRawHint,
                  false,
                  false,
                  !hasDraft,
                  () => this.controller.handleSendRaw(),
                ),
              )
              .when(snap.coachFresh, (el) =>
                el.child(
                  this.actionButton(
                    t,
                    "coach-btn-recoach",
                    "Re-coach",
                    "",
                    false,
                    false,
                    isBusy,
                    () => this.controller.requestCoaching(true),
                  ),
                ),
              ),
          )
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .when(isBusy, (el) =>
                el.child(
                  this.actionButton(
                    t,
                    "coach-btn-cancel",
                    "Cancel",
                    "Esc",
                    false,
                    false,
                    false,
                    () => this.controller.cancelCoaching(),
                  ),
                ),
              )
              .when(!isBusy, (el) =>
                el.child(
                  div()
                    .text_size(11)
                    .text_color(snap.enterArmed ? t.accent : t.dim)
                    .child(
                      snap.enterArmed
                        ? "Double-Enter armed — press ↵ again to send"
                        : "⇧↵ newline · Esc terminal",
                    ),
                ),
              ),
          ),
      );
  }
}
