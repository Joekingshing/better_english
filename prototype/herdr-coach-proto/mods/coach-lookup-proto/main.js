// THROWAWAY PROTOTYPE — Ticket #9 (Selection Lookup fixed non-modal OverlayKind::Window card)
// Zero focus steal, zero Esc binding, stops mouse-down propagation on the card so it cannot be dragged.
// Supports Flip-Above Strategy A (frame:none bottom-anchored box) & Strategy B (re-anchor on size change).

import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { theme, props, closeOverlay, shared, setShared } from "herdr";

const SPIN = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SHARED_LOOKUP_STATE = "coach_proto.lookup.state";
const SHARED_LOOKUP_DISMISS = "coach_proto.lookup.dismiss";
const SHARED_LOOKUP_HEIGHT = "coach_proto.lookup.measured_h";

export default class CoachLookupProto extends View {
  init() {
    this.lastReportedH = 0;
  }

  dismiss() {
    const ov = props()?.overlay;
    const st = shared(SHARED_LOOKUP_STATE);
    if (ov) closeOverlay(ov);
    setShared(SHARED_LOOKUP_DISMISS, `${st?.requestId ?? 0}:${Date.now()}`);
  }

  render() {
    const t = theme();
    const st = shared(SHARED_LOOKUP_STATE) ?? {
      requestId: 0,
      selection: "idempotent",
      phase: "loading",
      kind: null,
      headword: "",
      ipa: "",
      pos: "",
      meaning: "",
      note: "",
      glosses: [],
      flipped: false,
      flipStrategy: "A",
      boxHeight: 240,
    };

    const isFlipA = Boolean(st.flipped && st.flipStrategy === "A");
    const stopDrag = (_e, cx) => cx.stop_propagation();

    const card = v_flex()
      .id("lookup-card")
      .w_full()
      .max_w(360)
      .max_h(240)
      .rounded(8)
      .border_1()
      .border_color(t.border)
      .bg(t.popover)
      .shadow_md()
      .text_color(t.foreground)
      // Block dragging so card stays strictly attached to its selection (Ticket #8)
      .on_mouse_down("left", stopDrag)
      .on_size_change((sz) => {
        if (st.flipped && st.flipStrategy === "B" && Math.abs(sz.height - this.lastReportedH) >= 8) {
          this.lastReportedH = Math.round(sz.height);
          setShared(SHARED_LOOKUP_HEIGHT, { reqId: st.requestId, h: this.lastReportedH });
        }
      })
      // Compact top strip: selection preview (or headword once ready) + close ×
      .child(
        h_flex().flex_none().px(10).pt(8).pb(4).gap(8).items_start().justify_between()
          .child(
            st.kind === "word" && st.headword
              ? h_flex().flex_wrap().gap(6).items_baseline().flex_1().min_w(0)
                  .child(div().text_size(14).font_semibold().text_color(t.foreground).child(st.headword))
                  .when(Boolean(st.ipa), (el) => el.child(div().text_size(12).text_color(t.muted).child(st.ipa)))
                  .when(Boolean(st.pos), (el) => el.child(div().px(5).py(1).rounded(4).bg(t.raised).text_size(10.5).text_color(t.accent).child(st.pos)))
              : div().flex_1().min_w(0).truncate().text_size(12).font_medium().text_color(t.muted).child(st.selection || ""),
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
      // Scrollable content body (content-sized up to max_h so auto-sized window never collapses)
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
          // Loading placeholder
          .when(st.phase === "loading", (el) =>
            el.child(
              h_flex().gap(6).items_center().py(2)
                .child(div().text_size(12).text_color(t.accent).frames(SPIN, 90).child(SPIN[0]))
                .child(div().text_size(12).text_color(t.dim).child("Explaining…")),
            ),
          )
          // Error
          .when(st.phase === "error", (el) =>
            el.child(div().whitespace_normal().text_size(12).text_color(t.blocked).child(st.error || "Lookup failed")),
          )
          // Streaming / Done meaning
          .when((st.phase === "streaming" || st.phase === "done") && Boolean(st.meaning), (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(13)
                .line_height("19px")
                .text_color(t.foreground)
                .child(st.meaning),
            ),
          )
          // Optional note (word contrast/collocation or phrase usage/tone)
          .when((st.phase === "streaming" || st.phase === "done") && Boolean(st.note), (el) =>
            el.child(
              div()
                .w_full()
                .whitespace_normal()
                .text_size(11.5)
                .line_height("16px")
                .text_color(t.muted)
                .child(st.note),
            ),
          )
          // Sentence gloss chips (0-2 tricky phrases)
          .when((st.phase === "streaming" || st.phase === "done") && Array.isArray(st.glosses) && st.glosses.length > 0, (el) =>
            el.child(
              h_flex().flex_wrap().gap(5).pt(2)
                .children(
                  st.glosses.map((g) =>
                    h_flex().px(6).py(2).gap(4).rounded(5).border_1().border_color(t.border).bg(t.raised).text_size(11)
                      .child(div().text_color(t.accent).font_medium().child(g.en))
                      .child(div().text_color(t.dim).child("·"))
                      .child(div().text_color(t.muted).child(g.zh)),
                  ),
                ),
            ),
          )
          // Tiny latency footer when done (prototype telemetry)
          .when(st.phase === "done" && Boolean(st.timing), (el) =>
            el.child(
              h_flex().justify_end().pt(1)
                .child(
                  div().text_size(10).text_color(t.dim)
                    .child(`${st.kind ?? "lookup"} · ${st.timing.cached ? "cached" : `${st.timing.ttft}ms / ${st.timing.total}ms`}`),
                ),
            ),
          ),
      );

    // Strategy A (Flip-Above): transparent fixed-height container aligning the card to the bottom edge
    // so the card grows smoothly UPWARD as streaming tokens arrive with zero vertical jitter.
    if (isFlipA) {
      return v_flex().id("lookup-flip-a-shell").w_full().h(st.boxHeight ?? 240).justify_end().child(card);
    }
    return card;
  }
}
