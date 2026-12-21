# Self-contained `herdr-coach` Binary with an Auto-synced Cloned Layout

We ship the **Companion Daemon** (`herdr-coach`) as one self-contained binary that embeds the compiled `coach-composer` and `coach-lookup` Herdr mods. `herdr-coach install` / `sync` write the mods into `<appHome>/mods/` and clone Herdr's shipped `main` layout into a personal `main-coach` layout that docks the **Prompt Coaching** block. Each time it starts, `herdr-coach ensure` silently regenerates `main-coach` after a Herdr upgrade unless the user has edited it. We never edit `keys.json` without consent. We chose this because stock Herdr has no mod packaging, versioning, or compatibility check. It never docks a new mod into a shipped layout. Its `keys.json` replaces the defaults wholesale: once we edit it, the user stops receiving Herdr's new default shortcuts. And Herdr releases two to three times a week, so a frozen clone or manual-only sync would rot or nag.

## Considered Options

- **Shipping mods alongside the binary, or as a separate `herdr-mod` package**: Rejected. Two artifacts can drift apart on the WebSocket protocol, and Herdr offers no version gate to catch it. Embedding with `include_bytes` keeps mods and daemon in lockstep. The handshake still carries a protocol version, so a mismatch shows a "run `herdr-coach sync`" hint.
- **No layout change (open Prompt Coaching as a floating window via `palette` / `mod.open`)**: Rejected. It contradicts the docked fold-to-rail block chosen in [ADR-0001](0001-zero-fork-herdr-mods-and-companion-daemon.md), because a floating window covers the **Coding Agent**'s bottom input box.
- **Frozen clone, or manual / badge-only sync**: Rejected. The clone would silently miss upstream `main` fixes, or the user would be nagged several times a week. Auto-regeneration applies only while the clone's recorded hash matches. Once the user has edited it, `ensure` only shows a badge, and an explicit `sync` backs the user's version up as `main-coach.bak-<time>` before overwriting.
- **Silently merging global shortcuts into `keys.json`**: Rejected, because it would freeze the user's keymap against future Herdr defaults without their knowledge. The `palette` entries are always registered. Interactive installs ask before adding the global toggle (default yes) and ask about each conflicting key separately. Non-interactive (agent-driven) installs leave `keys.json` alone unless `--keys` is passed.
- **Relying on `PATH` to find `herdr-coach`**: Rejected. Windows Herdr never re-reads `PATH` after launch, and WSL-mode `exec()` sees the guest `PATH`. Instead, `install` writes the binary's absolute host path, plus its `/mnt/c/…` WSL form, into a generated `install.js` that the mods import.

## Consequences

- **Channels**:
  - GitHub Releases is the only artifact source, with one-line install scripts (`curl | sh`, `irm | iex`).
  - A Homebrew tap serves Mac users.
  - The repo carries the `herdr-mod` tag and a `RECIPE.md`, so it is listed on herdr.dev/mods for agent-driven installs.
  - Binaries are unsigned in v1, shipping only SHA256 checksums and GitHub artifact attestations.
  - Install locations: `~/.local/bin/herdr-coach` on macOS, `%LOCALAPPDATA%\Programs\herdr-coach\herdr-coach.exe` on Windows.
- **Install contract**:
  - Installs touch files only, so Herdr need not be running. If it is running, `install` also calls `herdr-app do layout.switch`.
  - Installs fail with "start Herdr once" if `<appHome>` (`$HERDR_APP_HOME` › `$XDG_CONFIG_HOME/herdr-app` › `~/.config/herdr-app` on every OS) does not exist yet.
  - Writes are transactional. Changes are staged outside `<appHome>` and backed up, then renamed into place atomically, because Herdr hot-reloads half-copied mod folders. Any failure restores everything.
  - Every install finishes with a `herdr-app check` smoke test.
- **`ensure` must fully detach**: Herdr's `exec()` waits for the child's stdout/stderr to close. So `ensure` spawns the daemon with stdio closed or redirected and returns immediately.
- **Uninstall**:
  - Removes both mods, so Herdr falls back to `main` on its own. Switches away from `main-coach` if it is active.
  - Deletes an unedited `main-coach`; an edited one is kept and the user is told.
  - Asks whether to remove our `keys.json` bindings. Bindings to a removed mod are silently ignored, so keeping them is harmless.
  - Removes script-installed binaries and the Windows `PATH` entry.
  - Keeps configuration and credentials unless `--purge` is passed.
- **Upstream tracking**:
  - CI builds on `macos-14`, `windows-latest`, and `ubuntu-latest`.
  - A daily job type-checks against Herdr's latest `api/released/*.d.ts` and runs `herdr-app check` on the latest Herdr, opening an issue on drift. Updates to the pinned `.d.ts` snapshot are human-reviewed.
  - Each `herdr-coach` release declares a minimum supported Herdr version, with no upper bound. The mods compare it with `updates().app.version` and show a badge if Herdr is too old.
- **Self-update**: The daemon checks GitHub Releases once a day and shows a badge when a newer version exists. Users upgrade with `herdr-coach update` or `brew upgrade`, and the upgrade then runs `sync` automatically.
- **Homebrew caveat**: `brew uninstall --zap herdr-app` deletes `<appHome>` and our mods with it. `herdr-coach doctor` detects this, and the fix is to rerun `install`.
