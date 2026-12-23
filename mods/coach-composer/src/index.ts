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
  checking,
  exec,
  focused,
  layout,
  nextCommand,
  run,
  settings,
  updates,
  window as herdrWindow,
} from "herdr";
import { WebSocket } from "websocket";
import { HOST_BIN, WSL_BIN } from "./install.js";
import type { HerdrHost, HostTimer, HostWebSocket } from "../../shared/herdr-host";
import { herdrTheme } from "../../shared/theme";
import { CoachComposerController } from "./controller";

function createLiveHerdrHost(cx: AsyncContext): HerdrHost {
  return {
    checking: () => checking(),
    settings: () => settings(),
    layout: () => layout(),
    updates: () => updates(),
    platform: () => herdrWindow()?.platform ?? "macos",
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
    notifyRender: () => {
      cx.notify();
    },
  };
}

export default class CoachComposerView extends View {
  private handle!: FocusHandle;
  private textarea!: TextareaState;
  private controller!: CoachComposerController;
  private lastTargetPane: { pane: string | null; terminal: string | null } | null = null;

  init(_props: Record<string, unknown> | undefined, cx: AsyncContext): void {
    this.handle = cx.focus_handle();
    this.textarea = TextareaState.new({
      placeholder: "Draft your Prompt Draft in English or mixed 中文/English…",
      rows: 4,
    });
    this.textarea.set_soft_wrap(true);

    const host = createLiveHerdrHost(cx);
    this.controller = new CoachComposerController(
      host,
      { hostBin: HOST_BIN, wslBin: WSL_BIN },
      {
        onFocusInput: () => {
          this.captureLastTarget();
          this.textarea.focus();
        },
        onBlurInput: () => {
          this.textarea.blur();
        },
        onFocusTargetPane: () => {
          if (this.lastTargetPane?.pane) {
            run("pane.focus", { pane: this.lastTargetPane.pane });
          } else if (this.lastTargetPane?.terminal) {
            run("pane.focus", { terminal: this.lastTargetPane.terminal });
          }
        },
      },
    );

    this.textarea.on("focus", (_e, innerCx) => {
      this.controller.setInputFocused(true);
      innerCx.notify();
    });
    this.textarea.on("blur", (_e, innerCx) => {
      this.controller.setInputFocused(false);
      innerCx.notify();
    });

    if (checking()) return;

    this.captureLastTarget();
    this.controller.init();
  }

  async close(): Promise<void> {
    await this.controller.close();
  }

  private captureLastTarget(): void {
    const f = focused();
    if (f?.terminal) {
      this.lastTargetPane = { pane: f.pane, terminal: f.terminal };
    }
  }

  render(_cx: Context): Element {
    // Pure render(): never call cx.notify(), closeOverlay(), or ws.write() here.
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
        .child(
          h_flex()
            .id("coach-rail-expand")
            .gap(8)
            .items_center()
            .cursor_pointer()
            .on_click(() => {
              this.captureLastTarget();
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
                  if (snap.health === "error") {
                    this.controller.triggerReconnect();
                  }
                })
                .child(div().size(7).rounded(4).flex_none().bg(dotColor))
                .child(
                  div()
                    .text_size(11)
                    .text_color(t.muted)
                    .child(snap.detail ?? statusLabel),
                ),
            ),
        );
    }

    return v_flex()
      .id("coach-composer-root")
      .size_full()
      .key_context("CoachComposer")
      .track_focus(this.handle)
      .bg(t.surface)
      .text_color(t.foreground)
      .on_size_change((sz) => {
        this.controller.onBlockResized(sz.width, sz.height);
      })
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
              .child(
                h_flex()
                  .id("coach-hdr-status")
                  .gap(5)
                  .items_center()
                  .cursor_pointer()
                  .on_click(() => {
                    if (snap.health === "error") {
                      this.controller.triggerReconnect();
                    }
                  })
                  .child(div().size(7).rounded(4).flex_none().bg(dotColor))
                  .child(
                    div()
                      .text_size(11)
                      .text_color(t.muted)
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
              .gap(6)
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
          .child(
            v_flex()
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
              .border_color(t.border)
              .bg(t.background)
              .overflow_y_scroll()
              .child(
                div()
                  .text_size(12)
                  .font_medium()
                  .text_color(t.foreground)
                  .child("Prompt Coaching"),
              )
              .child(
                div()
                  .text_size(11.5)
                  .text_color(t.muted)
                  .child(
                    snap.connected
                      ? "Companion Daemon authenticated and ready over localhost WebSocket."
                      : snap.detail ?? "Connecting to Companion Daemon…",
                  ),
              ),
          ),
      );
  }
}
