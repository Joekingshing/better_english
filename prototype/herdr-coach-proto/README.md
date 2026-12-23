# THROWAWAY PROTOTYPE — Herdr Coach UI & Integration Validation (Ticket #9)

> **Throwaway code** answering the concrete look, spatial footprint, and interaction questions in [Ticket #9](https://github.com/Joekingshing/better_english/issues/9). Never merge this directory into `main` as production code; capture validated decisions into the MVP spec and archive the prototype on a throwaway branch.

## Questions Being Validated

1. **Selection Lookup auto-popup card (`coach-lookup-proto`)**:
   - Fixed, non-modal `OverlayKind::Window` visual compactness & theme integration
   - **Flip-above jitter while streaming**: compare **Flip A** (`frame: "none"` bottom-anchored box) vs **Flip B** (standard window re-anchored on size change)
   - `~250 ms` settle feel for drag / double-click / triple-click (switchable between `150 / 250 / 400 ms`)
   - Accidental-popup rate during normal copying with Ticket #8 skip rules
   - `on_window_mouse_up("left")` ↔ `focused().selection` timing (shown live in **Diag**)
   - `panes()` scroll polling (150 ms) + `terminalRows()` text check for "selection moved" dismissal
2. **Prompt Coaching docked collapsible bottom block (`coach-composer-proto`)**:
   - Fold-to-rail (`layout.resize` between `34 px` rail and remembered expanded height) vertical resize feel
   - **Composer internal layout**: compare **Split** (side-by-side textarea + feedback card) vs **Stacked** (vertical)
   - `TextareaState` CJK IME composition feel
   - 2-beat `Cmd/Ctrl+Enter`, `Tab` (Apply to Edit), `Alt+Enter` (Inject Only), `Cmd+Alt+Enter` (Send Raw), `Esc` (cancel/blur)
3. **Stock-Herdr Prompt Draft injection & upstream PR judgment**:
   - Plain-text clipboard save/restore around `terminal.paste` + `200 ms` `PASTE_GAP` + `terminal.send_key("enter")`
   - Whether any of `terminal.paste_text`, `selection_bounds`, or `TextareaState.submit_on_enter` warrant upstream PRs to `herdrdev/herdr-app`
4. **Daemon `ensure` detachment & streaming**:
   - Measured `exec(ensure)` return time on macOS (must detach stdio immediately)
   - Both **Mock Fast Stream** (deterministic edge cases) and **Live `agy acp`** (`gemini-helium`, `thought_level: low`)

## Run / Clean Up

```sh
# 1. Install prototype mods + cloned layout (leaves main.json and keys.json untouched)
node prototype/herdr-coach-proto/proto.mjs install

# 2. Switch live Herdr window to main-coach-proto
node prototype/herdr-coach-proto/proto.mjs switch

# 3. Cleanly revert & remove every prototype file
node prototype/herdr-coach-proto/proto.mjs uninstall
```
