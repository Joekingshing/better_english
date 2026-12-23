import { View, div, type AsyncContext, type Context, type Element } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, setShared, shared } from "herdr";
import {
  SHARED_LOOKUP_DISMISS,
  SHARED_LOOKUP_STATE,
  type LookupSharedState,
} from "../../shared/protocol";
import { herdrTheme } from "../../shared/theme";

export default class CoachLookupView extends View {
  init(_props: Record<string, unknown> | undefined, _cx: AsyncContext): void {
    if (checking()) return;
  }

  private dismiss(): void {
    const prev = Number(shared(SHARED_LOOKUP_DISMISS) ?? 0);
    setShared(SHARED_LOOKUP_DISMISS, prev + 1);
  }

  render(_cx: Context): Element {
    // Pure render(): never call cx.notify() or closeOverlay() here.
    const t = herdrTheme();
    const state = shared(SHARED_LOOKUP_STATE) as LookupSharedState | undefined;
    const stopDrag = (_e: unknown, cx: Context): void => {
      cx.stop_propagation();
    };

    const card = v_flex()
      .id("lookup-card")
      .w_full()
      .rounded(8)
      .border_1()
      .border_color(t.border)
      .bg(t.popover)
      .shadow_md()
      .on_mouse_down("left", stopDrag)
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
            div()
              .flex_1()
              .min_w(0)
              .truncate()
              .text_size(12)
              .font_medium()
              .text_color(t.muted)
              .child(state?.selection || "Selection Lookup"),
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
      .child(
        v_flex()
          .id("lookup-body")
          .w_full()
          .max_h(192)
          .min_h(0)
          .px(10)
          .pb(9)
          .gap(6)
          .overflow_y_scroll()
          .child(
            div()
              .w_full()
              .whitespace_normal()
              .text_size(12.5)
              .text_color(t.foreground)
              .child(state?.meaning || "Select English text in a terminal pane to explain."),
          ),
      );

    // Flip-Above Strategy A: bottom-aligned card inside fixed-height transparent container.
    if (state?.flipped) {
      return v_flex()
        .id("lookup-flip-shell")
        .w_full()
        .h(state.boxHeight || 240)
        .justify_end()
        .child(card);
    }

    return card;
  }
}
