import { View, div, type AsyncContext, type Context, type Element } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, closeOverlay, props, setShared, shared } from "herdr";
import {
  LOOKUP_BODY_MAX_H,
  LOOKUP_MAX_H,
  LOOKUP_MAX_W,
  SHARED_LOOKUP_DISMISS,
  SHARED_LOOKUP_STATE,
  type LookupSharedState,
} from "../../shared/protocol";
import { herdrTheme } from "../../shared/theme";

const SPIN = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/**
 * Non-modal Selection Lookup card rendered inside `OverlayKind::Window` (`frame: "none"`).
 * Preserves Herdr v0.1.21 GPUI invariants:
 * - Zero focus steal (no focus_handle / track_focus)
 * - Zero Esc binding (Esc continues reaching the Coding Agent)
 * - Non-draggable (left mouse-down calls `cx.stop_propagation()`)
 * - Pure `render()` (never invokes `cx.notify()` or `closeOverlay()` during render)
 * - Flip-Above Strategy A: bottom-aligned card inside fixed-height transparent container
 */
export default class CoachLookupView extends View {
  init(_props: Record<string, unknown> | undefined, _cx: AsyncContext): void {
    if (checking()) return;
  }

  private dismiss(): void {
    const overlayId = (props() as { overlay?: string } | undefined)?.overlay;
    if (overlayId) {
      try {
        closeOverlay(overlayId);
      } catch {
        // Ignore if already closed by coach-composer.
      }
    }
    const prev = Number(shared(SHARED_LOOKUP_DISMISS) ?? 0);
    setShared(SHARED_LOOKUP_DISMISS, prev + 1);
  }

  render(_cx: Context): Element {
    // Pure render(): never call cx.notify() or closeOverlay() here.
    const t = herdrTheme();
    const state = (shared(SHARED_LOOKUP_STATE) as LookupSharedState | undefined) ?? {
      requestId: 0,
      selection: "",
      phase: "idle",
      kind: null,
      headword: "",
      ipa: "",
      pos: "",
      meaning: "",
      note: "",
      glosses: [],
      error: null,
      flipped: false,
      boxHeight: LOOKUP_MAX_H,
    };

    const stopDrag = (_e: unknown, cx: Context): void => {
      cx.stop_propagation();
    };

    const isWordHeader = state.kind === "word" && Boolean(state.headword);
    const showBodyContent = state.phase === "streaming" || state.phase === "done";
    const showGlosses =
      showBodyContent &&
      state.kind === "sentence" &&
      Array.isArray(state.glosses) &&
      state.glosses.length > 0;
    const showNote =
      showBodyContent &&
      state.kind !== "sentence" &&
      Boolean(state.note);

    const card = v_flex()
      .id("lookup-card")
      .w_full()
      .max_w(LOOKUP_MAX_W)
      .max_h(LOOKUP_MAX_H)
      .rounded(8)
      .border_1()
      .border_color(t.border)
      .bg(t.popover)
      .shadow_md()
      .text_color(t.foreground)
      .on_mouse_down("left", stopDrag)
      // Line 1 (Header): word headword + optional pure-single-word IPA + pos pill, OR truncated selection preview + close ×
      .child(
        h_flex()
          .flex_none()
          .px(10)
          .pt(8)
          .pb(4)
          .gap(8)
          .items_start()
          .justify_between()
          .child(
            isWordHeader
              ? h_flex()
                  .flex_wrap()
                  .gap(6)
                  .items_baseline()
                  .flex_1()
                  .min_w(0)
                  .child(
                    div()
                      .text_size(14)
                      .font_semibold()
                      .text_color(t.foreground)
                      .child(state.headword),
                  )
                  .when(Boolean(state.ipa), (el) =>
                    el.child(
                      div()
                        .text_size(12)
                        .text_color(t.muted)
                        .child(state.ipa),
                    ),
                  )
                  .when(Boolean(state.pos), (el) =>
                    el.child(
                      div()
                        .px(5)
                        .py(1)
                        .rounded(4)
                        .bg(t.raised)
                        .text_size(10.5)
                        .font_medium()
                        .text_color(t.accent)
                        .child(state.pos),
                    ),
                  )
              : div()
                  .flex_1()
                  .min_w(0)
                  .truncate()
                  .text_size(12)
                  .font_medium()
                  .text_color(t.muted)
                  .child(state.selection || "Selection Lookup"),
          )
          .child(
            div()
              .id("lookup-close")
              .flex_none()
              .px(5)
              .py(1)
              .rounded(4)
              .text_size(12)
              .text_color(t.dim)
              .cursor_pointer()
              .hover((s) => s.bg(t.hover).text_color(t.foreground))
              .on_mouse_down("left", stopDrag)
              .on_click(() => this.dismiss())
              .child("×"),
          ),
      )
      // Scrollable body (`max_h(192).overflow_y_scroll()` keeps auto-sized card compact without collapsing)
      .child(
        v_flex()
          .id("lookup-body")
          .w_full()
          .max_h(LOOKUP_BODY_MAX_H)
          .min_h(0)
          .px(10)
          .pb(9)
          .gap(6)
          .overflow_y_scroll()
          // Loading spinner
          .when(state.phase === "loading", (el) =>
            el.child(
              h_flex()
                .gap(6)
                .items_center()
                .py(2)
                .child(
                  div()
                    .text_size(12)
                    .text_color(t.accent)
                    .frames(SPIN, 90)
                    .child(SPIN[0]),
                )
                .child(
                  div()
                    .text_size(12)
                    .text_color(t.dim)
                    .child(
                      state.warming
                        ? "Warming up Coach Backend…"
                        : "Explaining…",
                    ),
                ),
            ),
          )
          // Transient inline error (auto-dismissed after ~3s without taking focus)
          .when(state.phase === "error", (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(12)
                .line_height("17px")
                .text_color(t.blocked)
                .child(state.error || "Selection Lookup failed."),
            ),
          )
          // Line 2 (Primary): Contextual Chinese meaning
          .when(showBodyContent && Boolean(state.meaning), (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(13)
                .line_height("19px")
                .text_color(t.foreground)
                .child(state.meaning),
            ),
          )
          // Line 3 (Optional): Word general-vs-technical contrast / collocation OR phrase usage/tone note
          .when(showNote, (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(11.5)
                .line_height("16px")
                .text_color(t.muted)
                .child(state.note),
            ),
          )
          // Line 3 (Sentence): 0-2 compact en -> zh gloss chips matching Prompt Coaching
          .when(showGlosses, (el) =>
            el.child(
              h_flex()
                .flex_wrap()
                .gap(5)
                .pt(2)
                .children(
                  state.glosses.map((g) =>
                    h_flex()
                      .px(6)
                      .py(2)
                      .gap(4)
                      .rounded(5)
                      .border_1()
                      .border_color(t.border)
                      .bg(t.raised)
                      .text_size(11)
                      .child(
                        div()
                          .text_color(t.accent)
                          .font_medium()
                          .child(g.en),
                      )
                      .child(div().text_color(t.dim).child("→"))
                      .child(div().text_color(t.muted).child(g.zh)),
                  ),
                ),
            ),
          )
          // Idle fallback
          .when(state.phase === "idle", (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(12)
                .text_color(t.dim)
                .child("Select English text in a terminal pane to explain."),
            ),
          ),
      );

    // Flip-Above Strategy A: fixed-height transparent container aligning the card to the
    // bottom edge (`justify_end()`) so streaming lines grow smoothly upward with zero jitter.
    if (state.flipped) {
      return v_flex()
        .id("lookup-flip-shell")
        .w_full()
        .h(state.boxHeight || LOOKUP_MAX_H)
        .justify_end()
        .child(card);
    }

    return card;
  }
}
