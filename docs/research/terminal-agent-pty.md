# Terminal Coding Agent PTY Input & Mouse Protocols

**Ticket:** [#4](https://github.com/Joekingshing/better_english/issues/4)  
**Date:** 2026-12-19  
**Scope:** Primary-source investigation of PTY input injection, multi-line/paste/special-token handling, mouse reporting vs. native selection, and Windows ConPTY vs. macOS PTY quirks for terminal **Coding Agents** (`agy` Antigravity CLI, Claude Code, OpenAI Codex CLI) running inside a Herdr (`herdr-app` + `herdr-core`) multiplexer workspace.

---

## Executive Summary & Design Implications

1. **Bracketed paste (`\x1b[200~...\x1b[201~`) is the universal, non-submitting injection transport**, enabled by all three **Coding Agents** (`agy`, Claude Code, Codex) via `DECSET ?2004h`. Newlines inside a bracketed paste frame are normalized to `\n` and never trigger submission. However, **large-paste collapsing** (`>800 chars` or `>3 lines` in Claude Code; `>1,000 chars` in Codex) turns pasted text into opaque chips (`[Pasted text #1 +N lines]`), so **Prompt Coaching** should avoid collapsing normal rewrites or clearly disclose when a long **Prompt Draft** will collapse.
2. **Replacing an in-progress Prompt Draft inside a TUI PTY is fragile; composing or editing in a Herdr-side overlay before injecting into an empty prompt (or keeping injection append-safe) is much cleaner.** Inside a raw PTY, `Ctrl+U` only clears a single line in multi-line composers, Vim Normal mode changes key semantics, and `Ctrl+C` behaves differently across agents (clears draft in Claude Code; interrupts/exits on double-press in `agy` and Codex).
3. **Preserve `/slash`, `@file`, `$skill`, and `!` tokens verbatim — and watch the trailing-cursor popup trap.** Pasting a **Prompt Draft** that starts with `/plan ...` preserves command dispatch on `Enter` in Codex, Claude Code, and `agy`. However, if a pasted string **ends directly on an `@file` or bare `/cmd` token** without trailing whitespace, composers that call `sync_popups()` on paste (verified in Codex `paste_input.rs`) open the completion popup, causing the user's next `Enter` to accept a suggestion instead of submitting.
4. **Mouse reporting is mode-dependent across all three Coding Agents and directly intercepts plain drag selection in fullscreen/alt-screen mode.** In inline mode (default `agy`, classic Claude Code, inline Codex), mouse tracking is off and Herdr's native `libghostty-vt` selection works directly. In fullscreen/alt-screen mode (`agy` `altScreenMode: "always"`, Claude Code `/tui fullscreen`, Codex alt-screen), all three enable SGR mouse tracking (`?1000h`/`?1002h`/`?1003h` + `?1006h`), swallowing plain drags for in-app selection/scrolling. Herdr (`herdr-app/src/terminal.rs`) already implements the industry-standard **`Shift`-drag bypass** (`takes_mouse() = vt.mouse_tracking() && !mods.shift`), which yields native `vt::SelectionPositions` and cell coordinates for anchoring a **Selection Lookup** popover.
5. **Windows ConPTY requires bundled modern `conpty.dll` + Win32/VT coordination; macOS PTY requires chunked/non-blocking writes.** Inbox Windows `conhost.exe` drops VT input replies and requires `ENABLE_VIRTUAL_TERMINAL_INPUT` for bracketed paste pass-through (`herdr-core` bundles `Microsoft.Windows.Console.ConPTY` v1.24 for this reason) and `?9001h` (`win32-input-mode`) or Kitty keyboard protocol so `Shift+Enter` is not downgraded to plain `\r`. On macOS XNU, `MAX_CANON = MAX_INPUT = TTYHOG = 1024` bytes means large **Prompt Draft** injections must be written asynchronously/chunked without splitting UTF-8 codepoints or escape sequences.

---

## 1. Terminal Input Protocols & Multi-Line / Paste Semantics

### 1.1 Protocol Standards

| Protocol | Wire Sequences | Purpose | Primary Source |
| :--- | :--- | :--- | :--- |
| **Bracketed Paste Mode** | Enable `CSI ? 2004 h`, Disable `CSI ? 2004 l`; frame pasted payload with `CSI 200 ~` (`\x1b[200~`) ... `CSI 201 ~` (`\x1b[201~`) | Distinguishes pasted text from typed keystrokes so embedded `\r`/`\n` and trigger keys do not submit or invoke shortcuts. | [XTerm Control Sequences (`Ps = 2004`)](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html) |
| **Kitty Keyboard Protocol** | Query `CSI ? u`; Push `CSI > flags u`; Pop `CSI < n u`; modified keys encoded as `CSI keycode ; modifiers [:event-type] u` (e.g. `Shift+Enter` = `\x1b[13;2u`, `Alt+Enter` = `\x1b[13;3u`) | Bitflags: `1` disambiguate escape codes, `2` report event types (press/repeat/release), `4` report alternate keys, `8` report all keys as escape codes, `16` report associated text. Separate stacks for main and alt screens. | [Kitty Keyboard Protocol Spec](https://sw.kovidgoyal.net/kitty/keyboard-protocol/) |
| **XTerm `modifyOtherKeys`** | Enable mode 2: `CSI > 4 ; 2 m`; Disable: `CSI > 4 ; 0 m`; encodes `Shift+Enter` as `\x1b[27;2;13~` (or `CSI 13;2u` with `formatOtherKeys`) | Fallback modified-key encoding for terminals/multiplexers without Kitty keyboard support (notably `tmux` with `extended-keys on`). | [XTerm Control Sequences (`modifyOtherKeys`)](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html); [`tmux/tmux` `tmux.1`](https://github.com/tmux/tmux/blob/master/tmux.1) |
| **Win32 Input Mode** | Enable `CSI ? 9001 h`, Disable `CSI ? 9001 l`; events encoded as `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` | Microsoft ConPTY protocol serializing full Win32 `KEY_EVENT_RECORD` structs (preserving `Shift+Enter`, `Ctrl+Space`, modifier-only keys) across VT pipes. | [`microsoft/terminal` Spec #4999](https://github.com/microsoft/terminal/blob/main/doc/specs/%234999%20-%20Improved%20keyboard%20handling%20in%20Conpty.md) |

### 1.2 Per-Agent Comparison (`agy`, Claude Code, Codex CLI)

| Capability | Antigravity CLI (`agy` v1.6.1) | Claude Code | OpenAI Codex CLI |
| :--- | :--- | :--- | :--- |
| **Bracketed Paste (`?2004h`)** | **Yes.** Emits `\x1b[?2004h` on startup and `\x1b[?2004l` on exit (verified via isolated PTY probe of `/home/joe/.local/bin/agy` 1.6.1 and binary sequence scan). | **Yes.** Emits `\x1b[?2004h`/`l` and parses `\x1b[200~...\x1b[201~` (verified in installed `claude` binary and official docs). | **Yes.** `execute!(stdout(), EnableBracketedPaste)` on Unix (`codex-rs/tui/src/tui.rs`); on Windows negotiates framed paste via `ENABLE_VIRTUAL_TERMINAL_INPUT` + `\x1b[?9001h` (`windows_console.rs`) and falls back to `PasteBurst` timing heuristic (`paste_burst.rs`). |
| **Keyboard Protocol** | Emits Kitty `\x1b[>5u` (`DISAMBIGUATE \| REPORT_ALTERNATE_KEYS`) + `\x1b[?u` probe (verified via PTY probe); also includes `\x1b[>4;2m` (`modifyOtherKeys` level 2) fallback in binary. | Supports Kitty keyboard protocol natively on Ghostty, Kitty, iTerm2, WezTerm, Warp, Windows Terminal 1.25+, foot, Alacritty 0.16+; provides `/terminal-setup` for VS Code, Cursor, Zed, older Alacritty (`terminal-config.md`). | Pushes Kitty `DISAMBIGUATE \| REPORT_ALTERNATE_KEYS` (+ `REPORT_EVENT_TYPES` except on Ghostty, iTerm2, and non-`csi-u` tmux); enables `modifyOtherKeys` mode 2 only in confirmed `csi-u` tmux (`keyboard_modes.rs`). Uses Win32 `INPUT_RECORD` / `?9001h` on Windows. |
| **Submit vs. Newline Keys** | `Enter` submits; `Shift+Enter`, `Ctrl+J`, `Option+Enter` (macOS with Option-as-Meta), or trailing `\` + `Enter` inserts newline (`cli/prompting.md`, `cli/reference.md`). | `Enter` submits; `Shift+Enter`, `Option+Enter` (macOS with Option-as-Meta), `Ctrl+J`, or `\` + `Enter` inserts newline. Rebindable via `chat:newline` / `chat:submit` (`terminal-config.md`). | `Enter` submits; `Shift+Enter` / modified `Enter` / `Ctrl+J` inserts newline (`chat_composer.rs`). |
| **Multi-line Bracketed Paste** | Inserts into prompt buffer **without submitting** (`cli/prompting.md`). | Inserts into prompt buffer **without submitting**. Strips invisible Unicode characters (bidi controls, zero-width spaces) on submit (`interactive-mode.md`). | Normalizes `\r\n` and `\r` to `\n`, strips control/escape sequences (`sanitize_user_text`), inserts **without submitting** (`paste_input.rs`). |
| **Large-Paste Collapse** | Media pastes (images/videos via `Ctrl+V` or paste) attach as chips; `$EDITOR` (`Ctrl+G`) available for large drafts (`cli/prompting.md`). | Collapses pastes of **`>800` characters OR `>3` lines** into `[Pasted text #N +M lines]`, stored in `~/.claude/paste-cache/`, expanded on submit and wrapped in `<pasted_content>` tags (`terminal-config.md`, `hooks.md`). | Collapses pastes of **`>1,000` characters** (`LARGE_PASTE_CHAR_THRESHOLD = 1000`) into an atomic placeholder element stored in `pending_pastes`, expanded on submit (`chat_composer.rs`, `paste_input.rs`). |
| **Unbracketed Paste Fallback** | Raw `\r`/`\n` outside `?2004h` would be parsed as keystrokes (risking premature submit). | Raw `\r`/`\n` outside `?2004h` risks premature submit. | `PasteBurst` state machine buffers rapid char streams (`>=3` chars within `8 ms` interval; `8 ms` Unix / `60 ms` Windows idle flush) and suppresses `Enter` submit for `120 ms` (`paste_burst.rs`). |

### 1.3 How Herdr Frames Pasted & Programmatic Text

Both `herdr-app` and `herdr-core` already follow safe bracketed-paste framing, with an important sanitization and timing detail:

- **`herdr-app/src/vt.rs` (`Vt::paste_bytes`)**: Checks `libghostty-vt`'s live `BRACKETED_PASTE` (`DECSET 2004`) state. When enabled, strips embedded `\x1b[201~` (preventing paste-escape injection) and wraps with `\x1b[200~...\x1b[201~`. When disabled, normalizes `\r\n` and `\n` to `\r` (note: outside bracketed paste, `\r` **will submit** in TUI Coding Agents!).
- **`herdr-core/src/input.rs` (`paste()`, `PASTE_GAP`, `Core::send_message`)**: Checks `screen.dec_mode(2004)`, strips `\x1b[201~`, wraps with `\x1b[200~...\x1b[201~`, and when programmatically submitting waits **`PASTE_GAP = 200 ms`** before writing the `Enter` key so the TUI finishes closing the paste transaction before receiving submit.
- **Comparison with Zed (`zed-industries/zed/crates/terminal/src/terminal.rs:2491–2496`)**: Zed strips *all* `\x1b` bytes inside bracketed paste (`text.replace('\x1b', "")`). For **Prompt Coaching** injection, stripping `\x1b` (or at minimum `\x1b[201~` and C0 controls other than `\n`/`\t`) from **Coach Backend** output is mandatory defense-in-depth against escape-sequence injection.

### 1.4 Special Tokens (`/slash` Commands, `@file` Mentions, `!` Shell Prefix) When Pasted

#### OpenAI Codex CLI (verified in `chat_composer.rs`, `paste_input.rs`, `slash_input.rs`, `completion_target.rs`)
1. `handle_paste()` -> `apply_paste_with_shell_prefix()` inserts the sanitized text (if `<= 1,000` chars) via `insert_str_at_target(..., ShellPrefixHandling::Interpret)` and then **unconditionally calls `self.sync_popups()`**.
2. **`/slash` commands**:
   - **Leading `/cmd args...`** (e.g., `/plan refactor auth`): Because the cursor ends after `args...`, `is_editing_command_name` is `false`, so the slash popup does **not** open. When the user later presses `Enter`, `try_dispatch_slash_command_with_args()` recognizes the known leading slash command and dispatches it with its arguments. Unknown slash-prefixed filesystem paths containing a second `/` (e.g., `/etc/hosts`, `/src/main.rs`) are explicitly treated as plain prompt text (`name.contains('/')` guard in `slash_input.rs`).
   - **Leading bare `/cmd`** (no trailing space/newline): Cursor stays inside the first-line `/cmd` token, so `sync_command_popup()` **opens the command completion popup** immediately after paste.
   - **Mid-prompt `/foo`**: Never executes as a command; stays literal text.
3. **`@file` / `$skill` mentions**:
   - **Mid-prompt `@src/main.rs`** (followed by whitespace and more words): `current_prefixed_token_range()` inspects only the token at the cursor, so the file-search popup does **not** open. The pasted `@src/main.rs` stays literal text (not converted into an atomic bound mention element, though the agent still sees the path).
   - **Trailing `@src/main.rs` (cursor immediately at end of token, no trailing space)**: `sync_popups()` matches the `@` token at the cursor and **opens the file-search / mentions popup**. If the user immediately presses `Enter`, Codex accepts the highlighted popup item rather than submitting the prompt!
4. **Leading `!` shell prefix**: Pasting `!git status` into an empty composer (`target.start() == 0`) with `ShellPrefixHandling::Interpret` switches Codex into bash/shell mode (though a leading `!` revealed only by expanding a `>1,000`-char paste placeholder is explicitly kept literal on submit, `chat_composer.rs:189`).

#### Claude Code (verified in `commands.md`, `interactive-mode.md`, `terminal-config.md`)
- **`/slash` commands**: Recognized **only at the start of the message** (supports chaining up to 6 skills, e.g., `/skill-a /skill-b args`). Mid-prompt file paths like `/tmp/notes.md` stay literal and do not trigger command execution (`interactive-mode.md`).
- **Collapsed-paste interaction**: Because pastes `>800` chars or `>3` lines collapse to `[Pasted text #1 +N lines]`, pasting a long multi-line **Prompt Draft** that begins with `/plan ...` collapses the entire block behind a placeholder chip (which also wraps the expanded text in `<pasted_content>` tags for Claude, `hooks.md`). For short inline rewrites (`<=3` lines, `<=800` chars), leading `/cmd args` inserts inline and dispatches normally on `Enter`.
- **`@file` mentions**: Inline `@path/to/file` in pasted text is passed cleanly to Claude as file context; as in Codex, leaving the cursor directly at the end of an `@token` risks activating the `@` suggestion dropdown.

#### Antigravity CLI (`agy` v1.6.1; verified in `at-mentions.md`, `slash-commands.md`, `cli/reference.md`)
- **`/slash` commands**: Commands (`/plan`, `/compact`, `/btw`, `/<skill>`, etc.) are parsed at the beginning of a prompt (including chained forms like `/plan /grill-me <task>`).
- **`@file` and `@subagent` mentions**: Typing `@` opens path completion; starting a prompt with `@<subagent>` routes the message directly to that subagent (`at-mentions.md`). Pasting rewritten prompts containing inline `@path` or leading `@subagent` preserves the literal token syntax.

#### Engineering Rules for Prompt Coaching Injection
- **Preserve verbatim**: Leading `/command` tokens, `@file` / `@subagent` mentions, `$skill` tokens, `!` prefixes, file paths, and fenced/inline code must be locked/preserved by the **Coach Backend** rewrite prompt.
- **Avoid popup hijacking on paste**: If a rewritten **Prompt Draft** ends with an `@token` or bare `/token`, append a trailing space (or keep punctuation after it) so the Coding Agent's `sync_popups()` does not hijack the user's `Enter` key.
- **Mind collapse thresholds**: In Claude Code, any bracketed paste exceeding `3 lines` or `800 chars` collapses into `[Pasted text #N]`, obscuring the coached English from inline review inside the TUI box. Showing the coached diff/rewrite in the Herdr UI **before** injecting keeps the teaching moment visible regardless of agent collapse behavior.

---

## 2. Terminal Mouse Reporting & Selection Interaction

### 2.1 Mouse Reporting Protocols (XTerm Spec)

| DECSET Mode | Name | Events Reported | Notes |
| :--- | :--- | :--- | :--- |
| `?9h` | X10 Compatibility | Button press only | Legacy; coordinates capped at 223 (`+32` single byte). |
| `?1000h` | Normal / VT200 | Button press, release, scroll wheel | Coordinates capped at 223 unless paired with `?1006h`. |
| `?1002h` | Button-Event (Cell Motion) | Press, release, wheel, **drag motion while button held** | Intercepts click-and-drag text selection. |
| `?1003h` | Any-Event (All Motion) | All of `?1002h` **plus unpressed hover motion** | High event volume; used by TUIs for hover highlights/tooltips. |
| `?1006h` | SGR Extended Encoding | `\x1b[<Cb;Cx;CyM` (press/motion) / `m` (release) | Unbounded decimal coordinates (`>223`), preserves release button identity; required for clean ConPTY translation. |
| `?1007h` | Alternate Scroll Mode | Converts wheel events to Up/Down arrows on alt-screen when mouse tracking is off | Disabled by Codex when mouse capture is active (`alternate_screen.rs`). |
| `CSI > Ps s` | `XTSHIFTESCAPE` | Controls whether `Shift` overrides mouse reporting (`Ps=0` allows override) | Respected by Ghostty unless `mouse-shift-capture = never`/`always`. |

Source: [XTerm Control Sequences](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html).

### 2.2 Mouse Reporting Behavior Across Coding Agents

| Coding Agent | Default / Inline Mode | Fullscreen / Alt-Screen Mode | Exact Sequences / Opt-Outs (Primary Sources) |
| :--- | :--- | :--- | :--- |
| **Antigravity CLI (`agy` v1.6.1)** | `altScreenMode: "default"` (inline conversation; alt-screen for `/diff`, artifacts, `/help`) or `"never"`: **Mouse reporting OFF** in conversation; native terminal selection & scrollback work directly. | `altScreenMode: "always"` (and full-screen panels like Agent View / `/diff` / artifacts): enters `\x1b[?1049h` and enables **drag + hover + SGR mouse reporting** (`?1002h`, `?1003h`, `?1006h`). | `antigravity.google/docs/settings.md` (`altScreenMode`); `agy changelog` (mouse hover leak fix, altscreen wheel scrolling, drag selection); `/home/joe/.local/bin/agy` binary (`\x1b[?1002h`, `\x1b[?1003h`, `\x1b[?1006h`, `\x1b[?1049h`). |
| **Claude Code** | Classic renderer (`/tui default`): **Mouse reporting OFF**; native terminal drag-select works directly. | Fullscreen renderer (`/tui fullscreen` or `CLAUDE_CODE_NO_FLICKER=1`): enters `\x1b[?1049h` and enables **SGR mouse reporting** (`?1000h`, `?1006h`, click/drag/hover/wheel). Captures plain drag for **in-app selection** (copies to OS clipboard via `pbcopy`/`wl-copy`/`xclip`/`Set-Clipboard`/OSC 52, **not** the terminal emulator's selection buffer!). | `code.claude.com/docs/en/fullscreen.md`; installed `claude` binary (`\x1b[?1000h`, `\x1b[?1006h`, `\x1b[?1049h`). Opt-outs: `CLAUDE_CODE_DISABLE_MOUSE=1` (disables all capture, restores native selection); `CLAUDE_CODE_DISABLE_MOUSE_CLICKS=1` (keeps wheel, still captures mouse so Shift-drag is still required). |
| **OpenAI Codex CLI** | Inline viewport mode: **Mouse reporting OFF**; native terminal selection works directly. | Alternate-screen transcript & overlays: enters `\x1b[?1049h` and enables **Normal + Drag + Hover + SGR** (`\x1b[?1000h\x1b[?1002h\x1b[?1003h` + `\x1b[?1006h`), handling in-app text selection (`text_selection.rs`). | `openai/codex` `codex-rs/tui/src/tui/alternate_screen.rs:60–68, 141–150`. Automatically suppresses mouse capture only when inside `tmux` with `mouse off` (`terminal_capabilities/tmux.rs`). |

### 2.3 How Terminal Emulators & Multiplexers Handle Selection Over Mouse-Reporting TUIs

| Host / Multiplexer | Mouse-Tracking Check | Modifier-Bypass Convention | Additional Controls / Nuances | Primary Source |
| :--- | :--- | :--- | :--- | :--- |
| **Herdr (`herdr-app`, Rust + GPUI + `libghostty-vt`)** | `vt.mouse_tracking()` (`GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING`) | **`Shift`+click/drag** (`takes_mouse(mods) = vt.mouse_tracking() && !mods.shift`). | Left-click when `takes_mouse` forwards to PTY and clears Herdr's native selection; otherwise runs `start_selection()` and emits `TerminalEvent::SelectionChanged` with `vt::SelectionPositions` + `vt.selection_text()`. Right-click **stays Herdr's context menu** even when the program tracks the mouse (unless `right_click_to_program = true` without Shift). | [`herdrdev/herdr-app` `src/terminal.rs:1330–1360, 3384–3446`](https://github.com/herdrdev/herdr-app/blob/main/src/terminal.rs); [`src/vt.rs:1589–1591`](https://github.com/herdrdev/herdr-app/blob/main/src/vt.rs) |
| **Zed / GPUI** | `modes.intersects(Modes::MOUSE_MODE)` (`CLICK \| DRAG \| MOTION`) | **`Shift`+click/drag** (`mouse_mode(shift, mode) = mode == ReportToTerminal && intersects(MOUSE_MODE) && !shift`). | Also supports a pane-level `MouseInputMode::LocalSelection` override that suppresses mouse reporting locally without holding Shift. Explicit regression fix (#60254) ensures `Shift`+drag starts a fresh selection rather than being swallowed as extend-selection. | [`zed-industries/zed` `crates/terminal/src/terminal.rs:377, 2561–2565, 4205–4283`](https://github.com/zed-industries/zed/blob/main/crates/terminal/src/terminal.rs) |
| **Ghostty** | `libghostty-vt` mouse tracking flags | **`Shift`+click/drag** (`mouse-shift-capture = false` default). | `mouse-shift-capture = never` prevents apps from overriding Shift bypass via `XTSHIFTESCAPE`. Also provides global `mouse-reporting = false` config and runtime `toggle_mouse_reporting` keybind action. | [`ghostty-org/ghostty` `src/config/Config.zig:958–985`](https://github.com/ghostty-org/ghostty/blob/main/src/config/Config.zig) |
| **WezTerm** | Terminal mouse reporting state | **`Shift`+click/drag** (`bypass_mouse_reporting_modifiers = "SHIFT"` default). | Configurable modifier (e.g., `"ALT"`), strips the bypass modifier before matching normal mouse selection assignments. | [`wezterm/wezterm` `bypass_mouse_reporting_modifiers.md`](https://github.com/wezterm/wezterm/blob/main/docs/config/lua/config/bypass_mouse_reporting_modifiers.md) |
| **Alacritty** | `TermMode::MOUSE_MODE` (`CLICK \| DRAG \| MOTION`) | **`Shift`+click/drag**. | Protocols `?1000`/`?1002`/`?1003` are mutually exclusive bitflags; `?1006` SGR and `?1005` UTF-8 encodings are mutually exclusive. | [`alacritty/alacritty` `alacritty_terminal/src/term/mod.rs:80, 1953–1973`](https://github.com/alacritty/alacritty/blob/main/alacritty_terminal/src/term/mod.rs) |
| **tmux** | Pane flag `#{mouse_any_flag}` | Outer terminal's **`Shift`+drag** (or `Option` in iTerm2, `Fn` in Terminal.app) bypasses tmux entirely. | With `set -g mouse on`, default `MouseDrag1Pane` checks `#{||:#{pane_in_mode},#{mouse_any_flag}}`: forwards `send -M` to mouse-reporting TUIs, else enters `copy-mode -M`. | [`tmux/tmux` `key-bindings.c:505–518`](https://github.com/tmux/tmux/blob/master/key-bindings.c); [`tmux.1`](https://github.com/tmux/tmux/blob/master/tmux.1) |

### 2.4 Critical Consequence for Selection Lookup in Herdr

- **In inline mode (`vt.mouse_tracking() == false`)**: Plain drag selection populates Herdr's `libghostty-vt` selection buffer, firing `TerminalEvent::SelectionChanged` with exact cell coordinates (`vt::SelectionPositions`) and `vt.selection_text()` — enabling zero-friction popover anchoring directly beneath the highlighted text (using Herdr's `grid.origin` + `grid.cell` geometry).
- **In fullscreen / alt-screen mode (`vt.mouse_tracking() == true`)**:
  - Plain drag is forwarded to the **Coding Agent** (`agy`, Claude Code, Codex). Herdr's `vt.selection_text()` stays **`None`** (even if the Coding Agent highlights text internally and writes it to the OS clipboard via `pbcopy`/OSC 52!).
  - **`Shift`+drag** bypasses mouse reporting in Herdr today, immediately producing a native Herdr selection with exact anchor coordinates and text.
  - **Opportunity for Herdr integration**: Because `herdr-app` owns the GPUI `TerminalView` mouse handler, **Selection Lookup** can support:
    1. Native Herdr selection (plain drag in inline mode; `Shift`+drag in mouse-reporting TUIs) with direct cell-anchored popover placement.
    2. An optional dedicated lookup gesture/modifier (e.g., `Alt`/`Option`+drag or double-click with modifier, or a temporary local-selection toggle modeled on Zed's `MouseInputMode::LocalSelection`) that reads cells straight from `libghostty-vt` without sending mouse events to the TUI and without polluting the user's normal code-copy clipboard.
    3. Note also: Herdr's `copy_on_select` setting (`terminal.rs:1544`) automatically copies on release when enabled, and Linux also writes to `PRIMARY`; any lookup-only gesture should avoid clobbering the clipboard unless the user explicitly copies.

---

## 3. Windows ConPTY vs. macOS PTY Quirks

| Dimension | macOS (Unix PTY / XNU) | Windows (ConPTY) | Concrete Impact & Mitigation |
| :--- | :--- | :--- | :--- |
| **Transport Model** | Raw kernel byte stream (`openpty`/`forkpty`); VT input bytes reach the child verbatim in raw mode (`!ICANON`). | Translation layer (`OpenConsole.exe` / `conpty.dll`): reads UTF-8 VT pipe (`VtInputThread.cpp`, 4 KB chunks), parses via `InputStateMachineEngine`, converts to Win32 `INPUT_RECORD`s or passes through raw strings when `ENABLE_VIRTUAL_TERMINAL_INPUT` is set. | Never assume Unix raw-byte transparency on Windows. Bundle modern `Microsoft.Windows.Console.ConPTY` (Herdr pins **v1.24.11911.0** `conpty.dll` + `OpenConsole.exe` in `packaging/windows/conpty.json` because inbox Windows `conhost.exe` drops input escape sequences). |
| **Bracketed Paste (`?2004h`)** | `\x1b[200~...\x1b[201~` passes straight through to the **Coding Agent**'s stdin parser. | `InputStateMachineEngine::ActionCsiDispatch` returns `false` for `200~`/`201~`, triggering `FlushToTerminal()` -> `WriteStringRaw()`. **Only child apps with `ENABLE_VIRTUAL_TERMINAL_INPUT` parse this as bracketed paste**; legacy `ReadConsoleInputW` readers (e.g. upstream `crossterm`, where `EnableBracketedPaste::execute_winapi()` returns `Unsupported`) receive raw `ESC [ 2 0 0 ~` key records unless they negotiate framed paste (as Codex does in `windows_console.rs`) or rely on `PasteBurst`. | Check `libghostty-vt`'s `DECSET 2004` state before wrapping. When `herdr-core` bundles ConPTY v1.24, VT-aware Coding Agents (`agy`, Claude Code, Codex with framed paste) receive `\x1b[200~...\x1b[201~` cleanly. Never emit `\x1b[200~` if `DECSET 2004` is off. |
| **Modified Keys (`Shift+Enter`, Kitty `CSI u`, `?9001h`)** | Kitty `CSI 13;2u` or `modifyOtherKeys` passes through intact. macOS caveat: Terminal.app/iTerm2 default Option key to dead-keys rather than Meta (`agy` handles macOS Option natively via `AGY_CLI_MAC_OPTION_AS_ALT`; Claude Code requires Option-as-Meta). | ConPTY emits `\x1b[?9001h` on startup (`VtIo.cpp:207–211`) to request `win32-input-mode` (`CSI Vk;Sc;Uc;Kd;Cs;Rc _`). Without `?9001h` (or Windows Terminal 1.25+ / modern ConPTY Kitty protocol), `Shift+Enter` degrades to plain `\r` and accidentally submits! Caveat: [`microsoft/terminal#17737`](https://github.com/microsoft/terminal/issues/17737) reports inaccurate `DECRQM ?9001` state, and leaving `?9001h` on breaks plain VT editors. | Follow `herdr-app/src/win32_keys.rs`: track `\x1b[?9001h`/`l` in the output stream and encode modified Enter/Escape via Win32 input mode when Kitty keyboard is not active. For **Prompt Coaching** multi-line injection, **prefer bracketed paste over synthesizing `Shift+Enter` sequences** to completely sidestep keyboard-protocol variance across OSes. |
| **UTF-8, CJK & Mixed Chinese+English** | Native UTF-8 byte stream; zero codepage or UTF-16 conversion. (`IUTF8` in `termios.h` only matters in canonical mode for `VERASE`.) | `VtInputThread.cpp:150` uses stateful `til::u8u16(..., u8State)` across 4 KB pipe reads (handles split multi-byte UTF-8, drops invalid UTF-8). Child consoles must use `CP_UTF8` (`SetConsoleCP(65001)` + `SetConsoleOutputCP(65001)`, as in `herdr-core/src/platform/windows_console.rs:48–49`) or `ReadConsoleInputW` to avoid CJK mojibake. BMP Chinese (`U+4E00–U+9FFF`) fits in one `WCHAR`; **non-BMP characters (Emoji, CJK Ext B+)** split across two `KEY_EVENT_RECORD` UTF-16 surrogate halves (`inputBuffer.cpp:778`; reassembled in `crossterm` `parse.rs:42–71`). | Always emit valid UTF-8 from Herdr. Keep BMP Chinese+English clean; be aware that non-BMP emoji in injected **Prompt Drafts** traverse UTF-16 surrogate pairs on Windows `ReadConsoleInputW` consumers. |
| **Buffer Limits & Write Chunking** | XNU `MAX_CANON = 1024`, `MAX_INPUT = 1024` (`bsd/sys/syslimits.h`), `TTYHOG = 1024`, `TTMAXHIWAT = 2048` (`bsd/sys/tty.h`). Blocking single-shot writes `>1–2 KB` can stall/deadlock if the child is simultaneously redrawing; canonical-mode lines `>1024` bytes truncate. | `CreatePipe(..., 0)` defaults to ~4 KB kernel pipe buffer; synchronous I/O on a single named pipe serializes reads and writes unless overlapped I/O is used (`herdr-core/src/platform/windows.rs:40–43`). | Always write injected **Prompt Drafts** through Herdr's existing async/queued PTY input channel (`herdr-core` `Gate` / overlapped pipes) rather than raw blocking `write()`, and never allow concurrent human typing to interleave mid-paste (`herdr-core/src/input.rs` `Gate::set_busy`). |
| **Mouse Events** | `?1000h`/`?1002h`/`?1003h` + `?1006h` travel verbatim between TUI and terminal emulator. | Win32 apps enabling `ENABLE_MOUSE_INPUT` **with `ENABLE_QUICK_EDIT_MODE` cleared** (`getset.cpp:368–381`) cause ConPTY to emit `\x1b[?1003;1006h` (`VtIo.cpp:723–728`). Incoming SGR mouse bytes pass through if `ENABLE_VIRTUAL_TERMINAL_INPUT` is set, else ConPTY translates SGR to `MOUSE_EVENT_RECORD` (`InputStateMachineEngine.cpp:382–401`). Legacy X10 reports can be misread as key records (why Codex explicitly writes `\x1b[?1006h` on Windows, `alternate_screen.rs:146–149`). | Rely on `libghostty-vt`'s SGR encoding (`?1006h`) when forwarding mouse events; Herdr's `vt.mouse_tracking()` sees ConPTY's synthesized `\x1b[?1003;1006h` automatically, so Shift-bypass works identically on Windows and macOS. |
| **Other OS-Specific Pitfalls** | `Cmd+C` vs `Ctrl+C`; macOS has no X11 `PRIMARY` selection. | Backspace `^H` (`0x08`) is interpreted by Claude Code on Windows as `Ctrl+Backspace` (delete word) unless `CLAUDE_CODE_BS_AS_CTRL_BACKSPACE=0` (`terminal-config.md`). Fullscreen diff-rendering in Claude Code can leave stale cells on some ConPTY hosts (`fullscreen.md`). | Avoid relying on synthetic Backspace loops to clear existing **Prompt Drafts**; normalize line endings to `\n` inside bracketed paste on both OSes. |

---

## 4. Recommendations for Downstream Architecture & UX Tickets

1. **Prompt Coaching Injection Transport**:
   - Inject rewritten **Prompt Drafts** via Herdr's existing PTY channel wrapped in **bracketed paste (`\x1b[200~...\x1b[201~`)** whenever `DECSET 2004` is active (true across `agy`, Claude Code, and Codex), with `\x1b` / `\x1b[201~` stripped and `\r\n` -> `\n` normalized.
   - **Never auto-submit** on injection (let the user review and press `Enter`; if an explicit "Apply & Send" action is ever offered, enforce a `>= 200 ms` `PASTE_GAP` before `\r`, matching `herdr-core/src/input.rs`).
   - **Do not try to erase arbitrary multi-line drafts inside the agent's PTY** via blind `Ctrl+U`/`Ctrl+C`/Backspace sequences; instead, draft or edit in a Herdr-hosted coaching composer/overlay (where Herdr owns the full **Prompt Draft** buffer) and inject the final accepted English once into the focused **Coding Agent** pane, OR document append-at-cursor semantics clearly if injecting directly.
   - **Token-safe rewrite contract**: Instruct the **Coach Backend** to preserve leading `/slash` commands, `@file` / `@subagent` mentions, `$skill` tokens, `!` prefixes, and code spans verbatim, and append a trailing space if the rewritten text ends on an `@` or `/` token so Codex/Claude/`agy` popups do not intercept `Enter`.
2. **Selection Lookup Interaction & Popover Anchoring**:
   - Hook into `herdr-app`'s `TerminalView` (`libghostty-vt` grid + `SelectionChanged` / pointer geometry) so **Selection Lookup** reads cells directly from the local VT grid without touching the **Coding Agent**'s PTY or clobbering the user's clipboard.
   - Support **plain drag** seamlessly when `vt.mouse_tracking() == false` (inline `agy`, classic Claude Code, inline Codex) and **`Shift`+drag** (Herdr's existing native bypass) — plus evaluate a dedicated zero-conflict lookup trigger (e.g., modifier+drag or local-selection hotkey) — when `vt.mouse_tracking() == true` (fullscreen `agy` / Claude Code / Codex).

---

## Primary Sources

- **Standards & Specs**
  - XTerm Control Sequences (Thomas Dickey): <https://invisible-island.net/xterm/ctlseqs/ctlseqs.html> (`DECSET ?1000/?1002/?1003/?1006/?1007/?2004`, `XTSHIFTESCAPE`, `modifyOtherKeys`)
  - Kitty Keyboard Protocol Specification: <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>
  - Microsoft ConPTY `win32-input-mode` Spec (#4999): <https://github.com/microsoft/terminal/blob/main/doc/specs/%234999%20-%20Improved%20keyboard%20handling%20in%20Conpty.md>
- **Antigravity CLI (`agy`)**
  - Local binary empirical PTY probe & VT sequence inspection: `/home/joe/.local/bin/agy` (v1.6.1) + `agy changelog`
  - Official CLI Reference: <https://antigravity.google/docs/cli/reference.md>
  - Official CLI Prompting & Interaction: <https://antigravity.google/docs/cli/prompting.md>
  - Official Settings (`altScreenMode`): <https://antigravity.google/docs/settings.md>
  - Official Mentions & Quoting: <https://antigravity.google/docs/at-mentions.md>
  - Official Slash Commands Overview: <https://antigravity.google/docs/slash-commands.md>
- **Claude Code**
  - Official Terminal Configuration (`Shift+Enter`, `/terminal-setup`, `tmux`, Windows Backspace, `>800 chars / >3 lines` paste collapse): <https://code.claude.com/docs/en/terminal-config.md>
  - Official Fullscreen Rendering (mouse capture, in-app selection, Shift/Option/Fn bypass, `CLAUDE_CODE_DISABLE_MOUSE`, `CLAUDE_CODE_DISABLE_MOUSE_CLICKS`, ConPTY stale cells): <https://code.claude.com/docs/en/fullscreen.md>
  - Official Interactive Mode & Commands (invisible Unicode cleanup, slash-command start-of-message rules): <https://code.claude.com/docs/en/interactive-mode.md>, <https://code.claude.com/docs/en/commands.md>, <https://code.claude.com/docs/en/hooks.md>
  - Local binary VT mode inspection: `claude.exe` (`\x1b[?1000h`, `\x1b[?1006h`, `\x1b[?1049h`, `\x1b[?2026h`, `\x1b[200~`/`\x1b[201~`)
- **OpenAI Codex CLI (`openai/codex`)**
  - Terminal modes & Windows framed paste: `codex-rs/tui/src/tui.rs`, `codex-rs/tui/src/tui/windows_console.rs`, `codex-rs/tui/src/tui/alternate_screen.rs`, `codex-rs/tui/src/terminal_capabilities/keyboard_modes.rs`, `codex-rs/tui/src/terminal_capabilities/tmux.rs`, `codex-rs/tui/src/terminal_capabilities/terminal_probe.rs`
  - Composer paste, collapse, popups, slash & `@` mentions: `codex-rs/tui/src/bottom_pane/chat_composer.rs`, `codex-rs/tui/src/bottom_pane/chat_composer/paste_input.rs`, `codex-rs/tui/src/bottom_pane/chat_composer/slash_input.rs`, `codex-rs/tui/src/bottom_pane/chat_composer/completion_target.rs`, `codex-rs/tui/src/bottom_pane/paste_burst.rs`, `codex-rs/tui/src/text_selection.rs`
- **Herdr, GPUI & Terminal Emulators / Multiplexers**
  - Herdr Desktop (`herdrdev/herdr-app`): `src/terminal.rs`, `src/vt.rs`, `src/win32_keys.rs`, `src/keys.rs`
  - Herdr Core (`herdrdev/herdr-core`): `crates/herdr-core/src/input.rs`, `crates/herdr-core/src/keys.rs`, `crates/herdr-core/src/platform/windows.rs`, `crates/herdr-core/src/platform/windows_pty.rs`, `crates/herdr-core/src/platform/windows_console.rs`
  - Herdr Runtime (`herdrdev/herdr`): `packaging/windows/conpty.json`, `src/client/input/windows_vti.rs`, `src/client/shell/mouse.rs`
  - Zed (`zed-industries/zed`): `crates/terminal/src/terminal.rs`, `crates/terminal_view/src/terminal_view.rs`
  - Ghostty (`ghostty-org/ghostty`): `src/config/Config.zig`
  - WezTerm (`wezterm/wezterm`): `docs/config/lua/config/bypass_mouse_reporting_modifiers.md`
  - Alacritty (`alacritty/alacritty`): `alacritty_terminal/src/term/mod.rs`
  - tmux (`tmux/tmux`): `tmux.1`, `key-bindings.c`
- **Windows ConPTY, Crossterm & macOS XNU**
  - Microsoft Terminal / ConPTY (`microsoft/terminal`): `src/host/VtInputThread.cpp`, `src/host/VtIo.cpp`, `src/host/getset.cpp`, `src/host/inputBuffer.cpp`, `src/terminal/parser/InputStateMachineEngine.cpp`, `src/terminal/parser/stateMachine.cpp`, `src/terminal/input/terminalInput.cpp`, issue [#17737](https://github.com/microsoft/terminal/issues/17737)
  - Crossterm (`crossterm-rs/crossterm`): `src/event/commands.rs`, `src/event/source/windows.rs`, `src/event/sys/windows/parse.rs`
  - macOS XNU (`apple-oss-distributions/xnu`): `bsd/sys/syslimits.h` (`MAX_CANON`, `MAX_INPUT`), `bsd/sys/tty.h` (`TTYHOG`, `TTMAXHIWAT`), `bsd/sys/termios.h` (`IUTF8`, `ICANON`)
