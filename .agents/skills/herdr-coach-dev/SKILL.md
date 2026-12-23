---
name: herdr-coach-dev
description: >-
  Operate herdr-coach during development: build the Companion Daemon and
  embedded TypeScript mods, run the sandboxed Herdr dev loop, verify with
  herdr-app check and tsc (or update Herdr .d.ts snapshots), or cut a release.
---

# Operating `herdr-coach` During Development

Runbook for building, sandboxing, verifying, and releasing `herdr-coach` (the Rust **Companion Daemon** and embedded TypeScript **Herdr Mod Pack**: `coach-composer` and `coach-lookup`).

- **Cutting a release, checking release artifacts, bumping the Homebrew tap, or changing the minimum supported Herdr version**: read [RELEASE.md](RELEASE.md).
- **Domain terms and architectural rationale**: consult [GLOSSARY.md](../../../GLOSSARY.md) and `docs/adr/0001`–`0005`.
- **Exact repo scripts and paths**: inspect `Cargo.toml`, the mod `package.json`, and `.github/workflows/` as the source of truth for script names and directory paths.

## 1. Build (Embedded-Mod Order)

`herdr-coach` compiles both mods into one self-contained binary via `include_bytes!` ([ADR-0003](../../../docs/adr/0003-self-contained-binary-with-auto-synced-cloned-layout.md)). Build order is strict:

1. **Bundle TypeScript mods first**: run the repo's mod build script to emit single-file ESM `main.js` for both `coach-composer` and `coach-lookup` (keeping each `mod.json` intact).
2. **Type-check against pinned snapshots**: run `tsc --noEmit` against the repo's pinned `herdr.d.ts` and `gpui-kit.d.ts`.
3. **Compile the Companion Daemon second**: run `cargo build` (or `cargo build --release` for latency or release checks) only after step 1 completes, so `include_bytes!` embeds the fresh bundles.
4. **Lockstep protocol edits**: whenever the localhost WebSocket contract ([ADR-0005](../../../docs/adr/0005-coach-prompts-streaming-protocol-and-latency-fast-paths.md)) changes incompatibly, bump `protocol_version` in both Rust and TypeScript in the same commit so stale installed mods display the `"run herdr-coach sync"` hint.
5. **Keep `install.js` generated**: `herdr-coach install` / `sync` generates `install.js` with the absolute host binary path (and `/mnt/c/…` WSL form on Windows) so mods resolve the binary by absolute path instead of `PATH`; keep `install.js` untracked and free of machine-local paths in source control.

**Done when:** both mod bundles build cleanly, `tsc --noEmit` exits `0`, and `cargo build` finishes after mod bundling with zero stale assets.

## 2. Sandboxed Local Dev Loop

Isolate every dev run with both `HERDR_APP_HOME` and `HERDR_COACH_HOME` so the developer's `~/.config/herdr-app`, `~/.config/herdr-coach`, and running `herdr-app` / `herdr-core` processes stay untouched.

### Setup & install

```sh
export HERDR_APP_HOME="$(mktemp -d /tmp/herdr-app-dev.XXXXXX)"
export HERDR_COACH_HOME="$(mktemp -d /tmp/herdr-coach-dev.XXXXXX)"
```

On Windows PowerShell, set `$env:HERDR_APP_HOME` and `$env:HERDR_COACH_HOME` to fresh directories under `$env:TEMP` and invoke `.\target\debug\herdr-coach.exe`.

1. **Seed `$HERDR_APP_HOME`** (`herdr-coach install` fails with `"start Herdr once"` until `layouts/main.json` exists):
   - *Interactive UI loop*: launch a sandboxed window once (`HERDR_APP_HOME="$HERDR_APP_HOME" herdr-app`) so Herdr populates `layouts/main.json` and runtime files.
   - *Headless CLI / `check` loop*: copy only `layouts/main.json` from an existing Herdr home into `$HERDR_APP_HOME/layouts/main.json` (read-only source).
2. **Install with `--no-keys`**:
   ```sh
   ./target/debug/herdr-coach install --no-keys
   ```
   Pass `--no-keys` in dev and automated installs: `keys.json` replaces Herdr's default bindings wholesale and freezes upstream shortcut updates ([ADR-0003](../../../docs/adr/0003-self-contained-binary-with-auto-synced-cloned-layout.md)). `install` stages changes outside `<appHome>`, swaps them atomically, clones `main` into `main-coach`, writes `install.js`, runs `herdr-app check`, and switches the sandbox window to `main-coach` if Herdr is already running.
3. **Run `doctor`**:
   - Zero-quota check (default): `./target/debug/herdr-coach doctor` — verifies installed mods, `main-coach` layout/hash, `install.js` target, WSL interop (Windows), `config.toml` schema, **Coach Backend** reachability, and credential presence.
   - Live probe (spends quota; run only when testing provider auth/TTFT): `./target/debug/herdr-coach doctor --probe`.
   - Credential hygiene ([ADR-0004](../../../docs/adr/0004-coach-config-credentials-and-failure-isolation.md)): supply BYOK keys via environment variables or `herdr-coach auth set <name> --stdin` (stored in `$HERDR_COACH_HOME/secrets.toml` with `0600` on Unix / DPAPI on Windows); omit plaintext `api_key` from `config.toml` and positional CLI args. Remember `AntigravityAcpAdapter` strips ambient `GEMINI_API_KEY` unless `auth = "gemini-api-key"` is explicitly set.
4. **Switch layout if Herdr started after `install`**:
   ```sh
   herdr-app do layout.switch '{"name":"main-coach"}'
   ```

### Iterate & hot-reload

- **Mod UI edits**: rebuild mods → rebuild `herdr-coach` → run `./target/debug/herdr-coach sync`. Herdr hot-reloads `$HERDR_APP_HOME/mods/` on file swap. Verify `herdr-app status` immediately after every reload: on a syntax or load error, Herdr keeps the old mod alive and reports the error in `status`, so a live window alone proves nothing. (If you temporarily copy a rebuilt bundle straight into `$HERDR_APP_HOME/mods/<name>/main.js` during tight styling loops, finish with a full embedded build + `sync`.) Note: `sync` backs up any hand-edited `main-coach.json` to `main-coach.bak-<time>` before regenerating.
- **Daemon or protocol edits**: rebuild mods + binary, stop the sandbox daemon PID recorded in `$HERDR_COACH_HOME/runtime.json`, run `./target/debug/herdr-coach sync`, then verify `./target/debug/herdr-coach ensure` returns promptly with detached stdio (no `exec()` hang; target < 100 ms cold / < 10 ms warm on macOS) and outputs `port`, `token`, and `protocol_version`.
- **Visual verification**: capture and inspect a full-pixel frame from the sandbox window before declaring UI work done:
  ```sh
  herdr-app shot /tmp/herdr-coach-dev.png
  ```

### Teardown

```sh
./target/debug/herdr-coach uninstall --purge
rm -rf "$HERDR_APP_HOME" "$HERDR_COACH_HOME"
```

**Done when:** sandboxed `install --no-keys`, `doctor`, hot-reload (`herdr-app status` clean + `herdr-app shot` inspected for UI edits), and `uninstall --purge` all pass with zero changes to `~/.config/herdr-app` or `~/.config/herdr-coach`.

## 3. Verification

Run every gate below before finishing a change:

1. **Rust tests**: `cargo test` — covers the **Companion Daemon** engine, incremental JSON streaming parser, Tier-1/2/3 masking and lossless restoration, `rewrite_segments` diff, `config.toml` hot-reload, transactional install/rollback, and localhost WebSocket `Origin` rejection + first-frame token auth.
2. **TypeScript type-check**: `tsc --noEmit` against the repo's pinned `herdr.d.ts` and `gpui-kit.d.ts`.
3. **Mod smoke tests**: run `herdr-app check` on both mods inside the sandboxed `<appHome>`:
   ```sh
   herdr-app check "$HERDR_APP_HOME/mods/coach-composer"
   herdr-app check "$HERDR_APP_HOME/mods/coach-lookup"
   ```
   Both must exit `0` with zero side-effect warnings. Because `herdr-app check` executes only `init()` and eager native materialization in a hidden window (skipping layout, paint, deferred slots, and async streaming), also verify live runtime state with `herdr-app status` and `herdr-app shot` whenever UI, keymaps, or overlays change.
4. **Windows & WSL checks** (when touching process spawn, paths, secrets, or injection): verify `CREATE_NO_WINDOW | DETACHED_PROCESS` detachment (no console flash), DPAPI `secrets.toml` round-trip, and in Herdr WSL mode verify `install.js` `/mnt/c/…` interop launch + `ws://127.0.0.1` reachability via `herdr-coach doctor`.

### Herdr & GPUI Mod Invariants

Verify every mod edit preserves these runtime constraints ([ADR-0001](../../../docs/adr/0001-zero-fork-herdr-mods-and-companion-daemon.md), [ADR-0005](../../../docs/adr/0005-coach-prompts-streaming-protocol-and-latency-fast-paths.md)):

- **Check-safe `init()`**: guard process spawns, `WebSocket`, and timers with `if (checking()) return;` so `herdr-app check` stays side-effect-free.
- **Pure `render()`**: drive selection-cleared, close-button, `panes().scroll`, and alt-screen dismissal from the `100 ms` poll timer (`AsyncContext`); call `cx.notify()` and `closeOverlay()` only outside `render()`.
- **GPUI keymap syntax**: bind composer shortcuts with descendant `>` predicates (`"CoachComposer > Input"`, `"CoachHasRewrite > Input"`), rather than `&&`, and keep `textarea.on("submit")` unbound (it fires on `Shift+Enter`).
- **Fresh overlay anchoring & Flip-Above**: omit `key` on `coach-lookup`'s `openOverlay({ kind: "window", frame: "none", ... })`, close the tracked overlay id before reopening so each selection anchors at fresh `at: { x, y }`, and preserve Flip-Above Strategy A (fixed-height transparent box with bottom-aligned `justify_end()` card and `stop_propagation` on card left mouse-down).
- **Window & scroll helpers**: alias `window as herdrWindow` from `"herdr"` to keep `globalThis.window.viewport_size()` intact, and scroll `lookup-body` with `max_h(192).overflow_y_scroll()`.
- **Non-intrusive focus & state**: keep `Esc` unbound inside `coach-lookup` (binding or trapping it interferes with the **Coding Agent**), and persist UI pause/height state in `state.json`, keeping `config.toml` read-only except on explicit backend switches.

## 4. Updating Pinned Herdr `.d.ts` Snapshots

Daily CI type-checks against upstream `herdrdev/herdr-app` `api/released/*.d.ts` and runs `herdr-app check` on the latest Herdr, opening an issue on drift ([ADR-0003](../../../docs/adr/0003-self-contained-binary-with-auto-synced-cloned-layout.md)). Snapshot updates are always human-reviewed:

1. Resolve the target upstream Herdr release tag and commit SHA (`herdrdev/herdr-app` publishes via git tags, not GitHub Releases):
   ```sh
   gh api repos/herdrdev/herdr-app/tags --jq '.[0] | {name, sha: .commit.sha}'
   ```
2. Fetch `api/released/herdr.d.ts` and `api/released/gpui-kit.d.ts` at that exact tag into the repo's pinned snapshot directory (leave `<appHome>/*.d.ts` untouched — Herdr overwrites it on every start):
   ```sh
   gh api "repos/herdrdev/herdr-app/contents/api/released/herdr.d.ts?ref=<tag>" -H "Accept: application/vnd.github.raw" > <snapshot-dir>/herdr.d.ts
   gh api "repos/herdrdev/herdr-app/contents/api/released/gpui-kit.d.ts?ref=<tag>" -H "Accept: application/vnd.github.raw" > <snapshot-dir>/gpui-kit.d.ts
   ```
3. Update the recorded upstream Herdr version and commit SHA alongside the snapshot.
4. Run `tsc --noEmit` and adapt `coach-composer` / `coach-lookup` to any breaking signature changes.
5. Rebuild mods + binary, run `herdr-app check` on both mods against that matching Herdr version, and verify in a sandboxed window (`herdr-app status` + `herdr-app shot`).
6. Check the declared **minimum supported Herdr version**: keep it unchanged for type-only or additive snapshots; bump it (following [RELEASE.md](RELEASE.md)) if mods now call an API introduced in the newer Herdr release.

**Done when:** pinned `.d.ts` files match the recorded upstream SHA, `tsc --noEmit` and `herdr-app check` exit `0` on the target Herdr version, and the minimum supported Herdr version reflects any newly required APIs.
