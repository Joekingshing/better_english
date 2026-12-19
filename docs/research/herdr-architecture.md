# Herdr Architecture, GPUI Extensibility, and Integration Research

**Ticket:** [#2 — Investigate Herdr open-source architecture, GPUI UI hooks, and upstream sync surface](https://github.com/Joekingshing/better_english/issues/2)  
**Primary sources inspected (2026-12-19):**
- [`herdrdev/herdr-app`](https://github.com/herdrdev/herdr-app) @ `11ca88ff7f968cf7bb6503b9707893ebb7b53bef` (`v0.1.21`, Apache-2.0)
- [`herdrdev/herdr-core`](https://github.com/herdrdev/herdr-core) @ `87897769d249586853732804463d7932d8b5fcde` (`v0.1.23`, Apache-2.0)
- [`herdrdev/herdr`](https://github.com/herdrdev/herdr) @ `fc0f99a5c54e40e60270c4f91c20ebaef03bb924` (Herdr 1 TUI, Apache-2.0)
- [`herdrdev/herdr-layout-examples`](https://github.com/herdrdev/herdr-layout-examples) @ `0ec967640bf854ffb839e9af06c1e0c328bc9815` (Apache-2.0)
- Official docs: [`herdr.dev`](https://herdr.dev/), [`herdr.dev/guide/`](https://herdr.dev/guide/), [`herdr.dev/core/`](https://herdr.dev/core/), [`herdr.dev/download/`](https://herdr.dev/download/)

---

## Executive Decision Summary

**Do NOT fork `herdr-app`.** Open-source Herdr 2 (`herdr-app` + `herdr-core`) is already engineered around a first-class, version-locked, JS-to-GPUI **mod and layout architecture** (`herdr-shell` + `gpui-kit`/`gpui-base` on QuickJS JIT) where every panel, popup, dialog, floating drawer, and context menu compiles directly to native GPUI elements without Electron or webviews.

| Strategy | Verdict | Why |
| --- | --- | --- |
| **1. Native Herdr Mods + Local Coach Backend Daemon (Zero-Fork)** | **Recommended default** | Ships on stock upstream signed macOS/Windows `herdr-app` binaries; survives auto-updates; gets native GPUI popups, `TextareaState` with full CJK IME, `terminalRows()` scrollback extraction, `on_window_mouse_up` cursor coordinates, and streaming **Coach Backend** traffic over local `WebSocket` (`ws://127.0.0.1`). |
| **2. Thin GPUI Hook + Companion Daemon (Upstream PRs or Tiny Patch)** | **Escalation path (~40–80 LOC)** | Closes 3 minor mod-API gaps: (a) selection pixel rect for keyboard-only selections, (b) clipboard-free `terminal.paste_text` without `hc send`'s 3 s quiet wait, and (c) exposing `TextareaState.submit_on_enter`. Best pursued as upstream PRs via Herdr's `mod-api.yml` workflow rather than a private fork. |
| **3. Direct Fork / Custom Build of `herdr-app`** | **Avoid** | High rebase churn (6 releases in 3.5 weeks, 10.6k-LOC `window.rs`, 6.7k-LOC `terminal.rs`, 78 vendored GPUI/QuickJS patches across 11 crates) plus heavy cross-platform toolchain/signing burden (Rust 1.95.0, Zig 0.16.0, LLVM `libclang`, Apple notarized DMG, Azure Windows code signing, and `herdr-core`'s bundled `conpty.dll`). |

---

## 1. Repository Structure, Licensing, and Architecture

### 1.1 GitHub Organization (`github.com/herdrdev`)

Herdr 2 separates the headless terminal runtime from the native GPU desktop client; the older `herdrdev/herdr` repo is the separate Herdr 1 TUI multiplexer:

| Repository | Role | License | Pinned Commit Examined |
| --- | --- | --- | --- |
| [`herdrdev/herdr-app`](https://github.com/herdrdev/herdr-app) | Native GPUI desktop client (`v0.1.21`); arranges spaces/tabs/panes and runs JS-to-GPUI mods | **Apache-2.0** ([`LICENSE`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/LICENSE), [`Cargo.toml#L7`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/Cargo.toml#L7)) | `11ca88ff` (2026-12-16) |
| [`herdrdev/herdr-core`](https://github.com/herdrdev/herdr-core) | Headless terminal runtime & `hc` CLI (`v0.1.23`); owns persistent PTYs/ConPTYs, `libghostty-vt`, OSC 7501 status, OpenRPC API, SSH/iroh networking | **Apache-2.0** ([`Cargo.toml#L6`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/Cargo.toml#L6)) | `87897769` (2026-12-18) |
| [`herdrdev/herdr`](https://github.com/herdrdev/herdr) | Legacy **Herdr 1 TUI** multiplexer (separate codebase; [`herdr-core/AGENTS.md#L27`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/AGENTS.md#L27) forbids copying from it) | **Apache-2.0** | `fc0f99a5` (2026-12-05) |
| [`herdrdev/herdr-layout-examples`](https://github.com/herdrdev/herdr-layout-examples) | Reference layouts and mods (`board`, `chat`, `threads`, `tmux-prefix`, etc.) | **Apache-2.0** | `0ec96764` (2026-11-02) |

**Dependency licensing:** [`herdr-app/deny.toml#L12-L31`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/deny.toml#L12-L31) enforces an allowlist of strictly permissive licenses (Apache-2.0, MIT, BSD-2/3, ISC, MPL-2.0, Zlib, OFL-1.1, Unicode-3.0). `vendor/ghostty` (`libghostty-vt`) is MIT; `gpui-pre` and `gpui-kit` are Apache-2.0. There are no GPL/AGPL dependencies.

### 1.2 Two-Process Runtime Split

1. **`herdr-core` (`hc`)** owns every **Coding Agent** process inside a persistent PTY (Unix) or ConPTY (Windows), tracks terminal state with `crates/ghostty-vt` (upstream `libghostty-vt`), parses **OSC 7501** status (`working`, `blocked`, `done`, `idle`), and serves a **49-method OpenRPC JSON-RPC 2.0 API** ([`schema/hc.openrpc.json`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/schema/hc.openrpc.json)) plus a **framed binary stream protocol** (`DATA=0`, `CREDIT=1`, `CLOSE=2`, `RESIZE=3`, `FOCUS=4`, `FACTS=5`, `AUTOMATIC_INPUT=6`, `SIZE_CONTROL=7`) over a Unix socket (macOS/Linux), Windows named pipe, or `hc connect` stdin/stdout ([`schema/README.md#L21-L65`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/schema/README.md#L21-L65)). Closing or restarting `herdr-app` leaves **Coding Agent** sessions alive.
2. **`herdr-app`** connects to `herdr-core` via `hc connect` ([`src/hc.rs#L1-L30`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/hc.rs#L1-L30)), maintains a local `libghostty-vt` instance per attached terminal pane (`crates/ghostty-sys` + [`src/vt.rs`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs)), renders terminals and UI on the GPU via `gpui-pre 0.3.14`, and embeds `crates/herdr-shell` (QuickJS JIT + `gpui-base`) to execute hot-reloading UI mods from `~/.config/herdr-app/mods/`. On Windows, `herdr-app` runs natively (DirectX/GPUI) and can talk either to native Windows `herdr-core` (ConPTY) or to a Linux `herdr-core` inside a chosen **WSL** distro ([`src/wsl.rs`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/wsl.rs), [`defaults/AGENTS.md#L920-L923`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/defaults/AGENTS.md#L920-L923)).

---

## 2. Native Extensibility, Mod API, and IPC Surface

### 2.1 What `herdr-app` Exposes Out of the Box

`herdr-app`'s entire chrome (sidebar, tab bar, pane headers, menus, dialogs, toasts) is built from the exact same **layout + mod** primitives exposed to users in `~/.config/herdr-app/` ([`defaults/AGENTS.md#L9-L21`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/defaults/AGENTS.md#L9-L21)):

- **Declarative layouts (`layouts/<name>.json`)**: Tree of `row`, `column`, `stack`, and `block` nodes holding `{ mod, props }`, `{ tab: "active", pane: {...} }`, `{ terminal }`, or `{ agent: "focused" }`, plus node-attached **`floating`** blocks (`edge`, `align`, optional `peek` drawer), root **`terminal_menu`** override (replaces terminal right-click popup), and root **`link_handlers`** ([`src/layout.rs#L13-L86`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/layout.rs#L13-L86)).
- **Keybindings (`keys.json`)**: Scoped sections (`global`, `layout:<name>`, `terminal`, `mod:<name>`) can dispatch any app command or `<mod>.<command>` delivered to a mod's `await nextCommand()` ([`defaults/AGENTS.md#L649-L685`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/defaults/AGENTS.md#L649-L685)).
- **Trusted JS-to-GPUI mods (`mods/<name>/main.js` + `mod.json`)**:
  - Capabilities granted by [`src/mods.rs#L1735-L1748`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/mods.rs#L1735-L1748): `NetworkGrant::Unrestricted`, `ExecuteGrant::Unrestricted`, `clipboard_read/write: true`, `storage: true`, read access to user home, write access to `~/.config/herdr-app`.
  - Live reactive host data (`api/herdr.d.ts`): `focused()` (including `selection`), `terminals()` (including per-terminal `selection`), `panes()` (including `scroll`), `agents()`, `spaces()`, `theme()`, `settings()`, `shared()`/`setShared()`.
  - Native GPU components (`api/gpui-kit.d.ts`): `div`, `h_flex`, `v_flex`, `Button`, `InputState`/`Input`, **`TextareaState`/`Textarea`**, `EditorState`/`Editor`, `TextView.markdown()`, `ScrollHandle`, `openOverlay({ mod, kind: "popup" | "dialog" | "window", at, width, height, frame })`, and passive window-wide pointer hooks `.on_window_mouse_move(...)` / `.on_window_mouse_up("left", ...)` ([`crates/herdr-shell/src/materialize.rs#L2356-L2386`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/herdr-shell/src/materialize.rs#L2356-L2386)).
  - Networking in `crates/herdr-shell/src/engine/quickjs/standard/`:
    - **`fetch()`** ([`fetch.rs#L10-L35`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/herdr-shell/src/engine/quickjs/standard/fetch.rs#L10-L35)): **buffered only** (8 MiB cap, 30 s timeout, returns `text()`/`json()`; **no `ReadableStream`/SSE and no `AbortSignal`**).
    - **`import { WebSocket } from "websocket"`** ([`websocket.rs#L1-L55`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/herdr-shell/src/engine/quickjs/standard/websocket.rs#L1-L55), [`api/gpui-kit.d.ts#L22325-L22343`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/api/gpui-kit.d.ts#L22325-L22343)) and **`import net from "net"`**: full **bidirectional streaming** (`read()`/`write()`/`close()`). Note `WebSocket.connect` forbids `Authorization`/`Cookie` handshake headers ([`websocket.rs#L96-L103`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/herdr-shell/src/engine/quickjs/standard/websocket.rs#L96-L103)), making a **local `ws://127.0.0.1:<port>` Coach Backend companion daemon** the natural streaming transport (handling provider auth, SSE decoding, token streaming, cancellation, and caching).
- **External IPC (`herdr-app.sock` and `hc`)**:
  - `herdr-app` listens on `$HERDR_APP_HOME/herdr-app.sock` (Unix domain socket on macOS/Linux; `uds_windows` AF_UNIX on Windows; [`src/control.rs#L8-L46`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/control.rs#L8-L46)), accepting newline-delimited JSON for `ls`, `status`, `shot`, and `do <command>`. It does **not** expose `openOverlay` or raw selection-text reads externally—those belong to mods inside `herdr-app`.
  - `herdr-core` exposes `hc` CLI + OpenRPC over local socket/named pipe (`terminal.list`, `terminal.read`, `terminal.send`, `terminal.keys`, `terminal.attach`, `events.subscribe`, `doc.get`/`doc.set`).

### 2.2 Exact Gaps Verified in `herdr-app v0.1.21`

| Capability Needed | Stock Mod API Status | Exact Cause in Source | Zero-Fork Workaround vs. Thin Native Hook |
| --- | --- | --- | --- |
| **Selection screen pixel rect** | **Cell coords only** (`{start:{row,col}, end:{row,col}}`) | `Grid::origin` and `Grid::cell` stay private in [`src/terminal.rs#L163-L170`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L163-L170); `AppWindow::pointer` updates only on `capture_any_mouse_down` ([`src/window.rs#L6561`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L6561)) and `open_menu` ([`src/window.rs#L4470`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L4470)), not on drag release! | **Zero-fork:** Any visible mod attaches `.on_window_mouse_up("left", ...)` + `.on_window_mouse_move(...)` to record exact window-px `e.position` and passes `at: { x, y }` to `openOverlay({ kind: "popup" })`. Covers mouse drags, double-clicks, and right-clicks. **Thin hook (~20 LOC):** Add `selection_bounds` (window px) to `TerminalSelectionState` for keyboard-only `terminal.select` / scrolled selections. |
| **Zero-delay, clipboard-free PTY text injection (with optional submit)** | **Missing from `COMMANDS`** | [`src/commands.rs`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/commands.rs) has `terminal.paste` (clipboard) and `terminal.send_key` (1 key), not `terminal.paste_text`. Meanwhile `hc send` ([`herdr-core/src/input.rs#L514-L580`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/input.rs#L514-L580)) enforces `quiet()` (3 s), `draft_wait` (up to 60 s), refuses `blocked` without `--force`, and always appends Enter. | **Zero-fork A (instant):** Mod calls `cx.write_to_clipboard(draft)` + `run("terminal.paste")` (+ optional `cx.sleep(200)` + `run("terminal.send_key", { keys: "enter" })`). Caveat: overwrites clipboard (non-text items cannot be restored via `cx.read_from_clipboard()`). **Zero-fork B (no clipboard):** Call `hc(["send", "--force", term, draft])` if user sets `draft_wait = 0` / `HC_QUIET_MS=0` (always submits). **Thin hook (~25 LOC):** Add `terminal.paste_text { text, terminal?, submit? }` calling `Vt::paste_bytes` + `TerminalView::send` directly. |
| **Streaming HTTP/SSE to Coach Backend** | **No SSE in `fetch()`** | [`fetch.rs#L10-L35`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/herdr-shell/src/engine/quickjs/standard/fetch.rs#L10-L35) buffers full body. | **Zero-fork:** Stream via `WebSocket.connect("ws://127.0.0.1:<port>")` to a local **Coach Backend** companion daemon. Clean, cross-platform, supports cancellation and local secret storage. |
| **Enter-to-submit vs. Shift+Enter newline in `TextareaState`** | **`submit_on_enter` not bridged** | `gpui-base` supports `submit_on_enter` ([`vendor/gpui-kit/crates/base/src/input/base/state.rs#L2529-L2532`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/vendor/gpui-kit/crates/base/src/input/base/state.rs#L2529-L2532)), but `herdr-shell` doesn't expose a setter; both `Enter` and `Cmd/Ctrl+Enter` insert `\n` and emit `submit` with `{ secondary, shift }`. | **Zero-fork:** Use `Cmd/Ctrl+Enter` to submit (`on("submit", e => if (e.secondary) ...)` and strip the inserted `\n` at cursor), or add a 10-LOC upstream PR exposing `set_submit_on_enter(bool)` on `TextareaState`. |

---

## 3. Terminal Selection, Coordinate Math, Scrollback Extraction, and PTY Injection

### 3.1 Mouse Text Selection & Screen Coordinates (`herdr-app`)

- **Mouse handling ([`src/terminal.rs#L3384-L3436`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L3384-L3436)):**
  - If the **Coding Agent** enables mouse tracking (`vt.mouse_tracking()`) and `Shift` is **not** held, clicks/drags are encoded via `vt.encode_mouse` and sent to the program (`TerminalView::mouse`, [`src/terminal.rs#L1334-L1361`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L1334-L1361)). Holding `Shift` always keeps mouse selection and right-click menu in Herdr (`takes_mouse`, `#L1329`).
  - Otherwise, `start_selection` -> `select(Press | Drag | Release)` converts window-relative `Point<Pixels>` via `local(&g, pos)` (`pos - g.origin`), divides by `g.cell.{width, height}` (applying optional RTL bidi shift), and feeds `libghostty-vt`'s gesture recognizer in 1/64-px subpixel precision (`SUBPIXEL`), supporting single drag, double-click word, triple-click line, Shift+click extend, and 50 ms edge autoscrolling ([`src/terminal.rs#L1522-L1605`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L1522-L1605), [`src/vt.rs#L1071-L1120`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs#L1071-L1120)).
  - On `Select::Release`, if `settings.copy_on_select` is `true` (default), Herdr copies `vt.selection_text()` to the OS clipboard while keeping the visual highlight ([`src/terminal.rs#L1598-L1605`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L1598-L1605), `#L1034-L1042`).
- **Internal screen coordinate mapping ([`src/terminal.rs#L2895-L2955`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L2895-L2955)):**
  - During `paint_grid`, `Grid::origin` is stored as the device-pixel-snapped top-left of cell `(0, 0)` in window coordinates (`bounds.origin + point(pad_x, pad_y + floor(spare / 2))`), and any visible cell `(col, viewport_row)` sits at `origin + point(cell.width * col, cell.height * viewport_row)`.
  - `TerminalView::selection_changed` ([`src/terminal.rs#L1055-L1061`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/terminal.rs#L1055-L1061)) emits `TerminalEvent::SelectionChanged`, which triggers `AppWindow::publish_selection` ([`src/window.rs#L2085-L2099`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L2085-L2099)) to push `selection: { start: { row, col }, end: { row, col } }` into `focused()` and `terminals()` and notify subscribed mods.
  - Rows in `SelectionPositions` are **zero-based screen/history coordinates** (`GHOSTTY_POINT_TAG_SCREEN`, counting from oldest retained history through active screen), stable across new output unless history is pruned or reflowed ([`src/vt.rs#L1136-L1150`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs#L1136-L1150)).

### 3.2 Cell & Scrollback Text Extraction

Two primary-source extraction mechanisms exist—both work cleanly across macOS and Windows:

1. **In-app `terminalRows(terminal, from, count)` (best for Selection Lookup):**
   - Calls `Vt::text_rows(from, count)` ([`src/mods.rs#L969-L1002`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/mods.rs#L969-L1002), [`src/vt.rs#L1430-L1461`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs#L1430-L1461)) directly on the attached `TerminalView`'s `libghostty-vt` grid.
   - Returns up to 128 rows per call (`{ total, rows: [{ cells: [{ text, wide }], wrapped }] }`), omitting wide-character spacer cells and exposing `wrapped` so a mod can reconstruct exact soft-wrapped sentences from `selection.start`..`selection.end` **plus surrounding context lines** without subscribing to terminal output or touching the clipboard.
   - Inside Rust, `Vt::selection_text()` ([`src/vt.rs#L1263-L1281`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs#L1263-L1281)) delegates to `ghostty_terminal_selection_format_alloc(..., unwrap: true, trim: true)`.
2. **Core `hc read <terminal> --lines N` / RPC `terminal.read` (best for full-session context):**
   - Reads the active screen plus up to `N` scrollback rows from `herdr-core`'s own `ghostty-vt` state; for full-screen alternate-screen TUIs, `herdr-core` can even stitch history via scrolling ([`herdr-core/src/api.rs#L459-L489`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/api.rs#L459-L489)).

### 3.3 PTY Input Injection & Platform Behavior (macOS vs. Windows ConPTY)

- **macOS / Unix ([`herdr-core/src/platform/unix.rs`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/platform/unix.rs)):** Standard POSIX PTYs, Unix domain sockets, login-shell environment inheritance.
- **Windows Native ConPTY ([`herdr-core/src/platform/windows_pty.rs`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/platform/windows_pty.rs)):**
  - **Bundled `conpty.dll` + `OpenConsole.exe`:** `herdr-core` dynamically loads Microsoft's newer `conpty\conpty.dll` shipped beside `herdr-core.exe` (falling back to `kernel32.dll`) because inbox Windows ConPTY drops escape sequences that **Coding Agents** depend on ([`windows_pty.rs#L28-L68`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/platform/windows_pty.rs#L28-L68), [`scripts/fetch-conpty.ps1#L1-L34`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/scripts/fetch-conpty.ps1#L1-L34)).
  - **Win32 Input Mode (`CSI ?9001h`):** ConPTY requests `win32-input-mode` so modified keys like Shift+Enter survive; `herdr-core` replays `CSI ?9001h` on attach, and `herdr-app` watches for it in [`src/win32_keys.rs#L1-L56`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/win32_keys.rs#L1-L56) (while still respecting negotiated Kitty keyboard protocol).
  - **Process isolation & `.cmd` shims:** Processes run inside a Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`); npm-installed `.cmd`/`.bat` agents are invoked through `cmd.exe` with BatBadBut quoting ([`windows_pty.rs#L127-L169`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/platform/windows_pty.rs#L127-L169)).
- **Windows WSL mode:** `herdr-app` stays a native Windows GPUI app while running `herdr-core` inside a WSL Linux distro (`settings.wsl`), avoiding ConPTY quirks altogether for WSL-based **Coding Agents**.
- **Bracketed paste & submit safety:** Both `herdr-app` (`Vt::paste_bytes`, [`src/vt.rs#L1803-L1810`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/vt.rs#L1803-L1810)) and `herdr-core` (`input::paste`, [`herdr-core/src/input.rs#L365-L368`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/input.rs#L365-L368)) check DEC mode `2004`, strip embedded `\x1b[201~`, and wrap multiline UTF-8 text in `\x1b[200~...\x1b[201~`. Crucially, `herdr-core` waits `PASTE_GAP = 200ms` between paste and `\r` ([`input.rs#L14`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/src/input.rs#L14), `#L566`) so TUI **Coding Agents** (Claude Code, Codex, Pi) treat the pasted **Prompt Draft** and the Enter submit as distinct events.

---

## 4. UI Mechanics in Herdr's GPUI Stack

### 4.1 Minimal Cursor-Anchored **Selection Lookup** Popover

1. **Positioning & Dismissal (`OverlayKind::Popup`):**
   - Call `openOverlay({ mod: "coach-lookup", kind: "popup", at: { x, y }, width: 340, height: 320, props: { text, context, terminal } })` ([`api/herdr.d.ts#L486-L518`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/api/herdr.d.ts#L486-L518)).
   - `render_overlays` ([`src/window.rs#L5755-L5772`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L5755-L5772)) places the popup with GPUI's `anchored().position(point(at.x.max(8), at.y.max(8))).snap_to_window_with_margin(px(8.0))` ([`src/window.rs#L6024-L6029`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L6024-L6029)), auto-clamping inside the window.
   - `set_fit_content(true)` ([`src/window.rs#L4582-L4587`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L4582-L4587)) shrinks height to content up to `height`. Clicking anywhere outside or pressing `Escape` dismisses the popup and automatically restores keyboard focus to the active terminal pane ([`src/window.rs#L4691-L4696`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L4691-L4696)).
2. **Coordinate capture without a fork:**
   - Because `AppWindow::pointer` records mouse-down rather than drag-release, our always-mounted companion mod (e.g., the inline composer or a thin status/toolbar block) attaches `.on_window_mouse_up("left", (e, cx) => ...)` and `.on_window_mouse_move(...)`.
   - When the user triggers **Selection Lookup** via (a) a keyboard shortcut (`keys.json` -> `coach.lookup`), (b) a custom right-click `terminal_menu` entry (`target.terminal`, where `open_menu` updates `self.pointer` to the click point), or (c) an explicit post-selection trigger, the mod reads `focused().selection`, extracts the highlighted span + +/-2 surrounding lines via `terminalRows()`, opens the `popup` at the tracked cursor coordinates, and streams the explanation from the local **Coach Backend** over `WebSocket` into a `TextView.markdown()` / styled `v_flex()` card.

### 4.2 Inline Pre-Send **Prompt Coaching** Composer Slot

1. **Native CJK IME Verified:**
   - `gpui-base`'s shared `InputBaseState<M>` (backing `InputState`, **`TextareaState`**, and `EditorState`) implements GPUI's `EntityInputHandler` with full `replace_and_mark_text_in_range` preedit/marked-text composition and explicit Chinese pinyin test coverage (`"n"` -> `"ni"` -> `"你"`, `"中"`; [`vendor/gpui-kit/crates/base/src/input/base/state.rs#L4909, L5272, L6915, L9275-L9277, L10173-L10452`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/vendor/gpui-kit/crates/base/src/input/base/state.rs#L4909)). Combined with Herdr's vendored macOS/Windows `gpui-pre` patches (including Windows dead-key / native text input handling in `vendor/gpui-pre-windows`), mixed Chinese + English **Prompt Drafts** compose natively on both macOS and Windows.
2. **Two Zero-Fork Slot Placements:**
   - **Option A — Docked bottom block in a cloned layout:** Clone `main` via `layout.clone`, wrap the `main` tab block inside a `column` with a collapsible bottom sibling block `{ id: "coach-composer", type: "block", size: { px: 120 }, min: 56, max: 320, content: { mod: "coach-composer" } }`. Toggle visibility with `run("layout.toggle", { id: "coach-composer" })`, resize programmatically with `run("layout.resize", { id: "coach-composer", px })` ([`src/window.rs#L4118-L4145`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window.rs#L4118-L4145)), and return focus to the terminal via `textarea.blur()` (backed by GPUI patch G6 `Window::yield_focus`, [`vendor/PATCHES.md#L50`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/vendor/PATCHES.md#L50)). Note: toggling/resizing a docked block resizes the terminal pane above it.
   - **Option B — Floating bottom bar (`floating` node) or kept `OverlayKind::Window`:** A `floating` block anchored to `edge: "bottom", align: "center"` on `main` ([`src/window/floats.rs#L74-L90`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/window/floats.rs#L74-L90)) automatically sizes to its content (`TextareaState.set_auto_grow(1, 6)`), never triggers terminal grid reflow on expand/collapse, and occludes clicks underneath. (Alternatively, `openOverlay({ kind: "window", key: "coach", keep: true })` provides a persistent, movable, content-sized composer window.)
3. **Draft -> Coach -> Inject flow:** User presses a toggle/focus hotkey (`keys.json` -> `coach.focus`), writes a mixed Chinese/English **Prompt Draft** in `TextareaState`, receives streamed grammar / terminology / idiomatic rewrite cards from the local **Coach Backend** daemon over `WebSocket`, accepts or edits the rewrite, and sends it into the focused **Coding Agent** pane (clipboard + `terminal.paste` + 200 ms + `terminal.send_key: enter` on stock Herdr, or `terminal.paste_text` if added upstream), then calls `textarea.blur()` to hand keyboard focus straight back to the **Coding Agent**.

---

## 5. Upstream Sync Surface & macOS / Windows Build Reality

### 5.1 Upstream Velocity & Compatibility Contract

- **High release cadence:** `herdr-app` shipped 6 releases (`0.1.16` -> `0.1.21`) between 2026-11-14 and 2026-12-08 ([`CHANGELOG.md#L1-L120`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/CHANGELOG.md#L1-L120)), with frequent internal refactors in `src/window.rs` (10,630 LOC) and `src/terminal.rs` (6,738 LOC).
- **Strong Mod API stability guarantees:**
  - `herdr-app` locks its public mod declarations in `api/released/herdr.d.ts` and `api/released/gpui-kit.d.ts`; CI fails on breaking TypeScript API regressions ([`herdr-app/AGENTS.md#L14-L21`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/AGENTS.md#L14-L21)).
  - `herdr-core` similarly locks `schema/released.openrpc.json` with additive-only compatibility inside protocol generation 1 ([`herdr-core/schema/README.md#L12-L19`](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/schema/README.md#L12-L19)).
  - Personal mods (`mods/<ours>/`), personal/cloned layouts (`layout.clone`), and edited `keys.json` files are **preserved untouched** across upstream auto-updates, while shipped defaults upgrade in place ([`defaults/AGENTS.md#L214-L243, L649-L651`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/defaults/AGENTS.md#L214-L243)).
  - Upstream actively merges community mod-API PRs (see 15+ mod-API PRs credited in `0.1.16`–`0.1.19` alone) and provides a dedicated issue template [`.github/ISSUE_TEMPLATE/mod-api.yml`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/ISSUE_TEMPLATE/mod-api.yml).

### 5.2 Build, Toolchain, and Packaging Reality (if ever building from source)

| Dimension | macOS | Windows |
| --- | --- | --- |
| **Pinned CI Toolchain** ([`ci.yml#L22-L24`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/workflows/ci.yml#L22-L24)) | Rust `1.95.0`, Zig `0.16.0` (builds `vendor/ghostty` `libghostty-vt.a`), Xcode SDK (`xcrun --show-sdk-path`, [`ghostty-sys/build.rs#L74-L79`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/crates/ghostty-sys/build.rs#L74-L79)) | Rust `1.95.0` (MSVC), Zig `0.16.0` (`x86_64-windows-msvc` `ghostty-vt-static.lib`), LLVM/Clang (`LIBCLANG_PATH=C:\Program Files\LLVM\bin` for `bindgen`, [`ci.yml#L101-L103`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/workflows/ci.yml#L101-L103)) |
| **Vendored Patch Burden** ([`vendor/PATCHES.md#L18-L35`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/vendor/PATCHES.md#L18-L35)) | 78 downstream patches across 11 vendored crates (`gpui-pre*`, `gpui-base`, `quickjs-jit-runtime`, `zed-xim`) + `vendor/ghostty` git submodule | Same vendored stack (`gpui-pre-windows` carries 6 patches; `herdr-shell` unit tests currently run only on Linux in CI, [`ci.yml#L107-L115`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/workflows/ci.yml#L107-L115)) |
| **Official Targets & Packaging** ([`release.yml#L61-L72`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/workflows/release.yml#L61-L72), [`scripts/package`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/scripts/package)) | Primary: `macos-aarch64` (`Herdr.app` + notarized `Herdr.dmg` + Homebrew cask); `macos-x86_64` cross-built in CI (`macos-15` + Rosetta check) | `windows-x86_64` (`herdr-app.exe` tar.gz + PowerShell installer + Start menu entry + optional WSL mode); `herdr-core` bundles Microsoft `conpty.dll` + `OpenConsole.exe` |
| **Signing & Auto-Update** ([`release.yml#L170-L310`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/.github/workflows/release.yml#L170-L310), [`src/update.rs#L9-L12`](https://github.com/herdrdev/herdr-app/blob/11ca88ff7f968cf7bb6503b9707893ebb7b53bef/src/update.rs#L9-L12)) | Apple Developer ID cert (`APPLE_CERTIFICATE_P12`) + App Store Connect notarization; source builds disable auto-update (`HERDR_APP_RELEASE=1` required) | Azure Artifact Signing (`herdr-app.exe`); source builds disable auto-update |

---

## 6. Concrete Architectural Recommendation

1. **Build on unmodified upstream Herdr 2 as a Mod Pack + Local Coach Backend Daemon:**
   - **UI layer (Herdr mods in `~/.config/herdr-app/mods/`):**
     - `coach-composer` (docked collapsible block or floating bottom bar using `TextareaState` with native CJK IME, streaming rewrite/grammar cards, and one-keystroke injection into the focused **Coding Agent**).
     - `coach-lookup` (`OverlayKind::Popup` anchored at tracked `on_window_mouse_up` / `terminal_menu` coordinates, reading selected text + context rows via `terminalRows()` without touching the clipboard).
     - Optional custom `terminal_menu` wrapper adding `"Explain selection"` beside standard pane actions.
   - **Service layer (local Coach Backend daemon):** Lightweight local process exposing `ws://127.0.0.1:<port>` for streaming **Prompt Coaching** and **Selection Lookup** tokens (working around `herdr-shell`'s buffered `fetch()`), managing provider credentials/models, and caching lookups.
2. **Validate the 3 UX edge cases in an early prototype before considering any Rust patches:**
   - Test `TextareaState` CJK IME + `Cmd/Ctrl+Enter` submission ergonomics on macOS and Windows.
   - Test clipboard-preserve vs. `hc send` latency for **Prompt Draft** injection into Claude Code / Codex / Pi on macOS and Windows (ConPTY and WSL).
   - Test `on_window_mouse_up` + `focused().selection` timing when releasing a mouse drag over a terminal pane.
3. **If any of the 3 mod-API gaps hurt daily UX, open small upstream PRs (`herdrdev/herdr-app`) rather than forking:**
   - `terminal.paste_text { text, terminal?, submit? }` (~25 LOC in `src/commands.rs`, `src/window.rs`, `src/terminal.rs`).
   - `selection_bounds` (window px) alongside `selection` in `focused()` / `terminals()` (~20 LOC in `src/terminal.rs`, `src/window.rs`).
   - `TextareaState.set_submit_on_enter(bool)` (~15 LOC in `crates/herdr-shell/src/entities.rs`).
