# Herdr Coach — Agent Install Recipe (`herdr.dev/mods`)

Install **Herdr Coach** (`herdr-coach`), a zero-fork bilingual English companion for terminal **Coding Agents** (`agy`, Claude Code, OpenAI Codex CLI, and any other terminal agent running inside unmodified Herdr `>= 0.1.21`).

It ships as a single self-contained **Companion Daemon** binary (`herdr-coach`) embedding two native GPUI Herdr mods:

- **`coach-composer`**: Docked, fold-to-rail bottom **Prompt Coaching** block (Split drafting + streaming idiomatic rewrite, `中文 → English` phrasing chips, and concise Chinese notes) cloned into layout `main-coach`.
- **`coach-lookup`**: Non-modal, hotkey-free **Selection Lookup** card anchored directly next to highlighted English text in Herdr terminal panes without stealing focus.

---

## Agent Installation Rules (Read First)

1. **Always default to `--no-keys` during automated or agent-driven installs.**
   - Herdr's `<appHome>/keys.json` replaces Herdr's built-in default shortcuts wholesale. Editing `keys.json` freezes future upstream Herdr default shortcuts.
   - All **Herdr Coach** commands are always available from Herdr's Command Palette (`Toggle Prompt Coach`, `Pause / Resume Selection Lookup`, `Switch Coach Backend`) without touching `keys.json`.
2. **Require explicit user consent before modifying `keys.json`.**
   - Only run `herdr-coach install --keys` (adding `Cmd+J` on macOS or `Ctrl+Shift+J` on Windows/Linux) after explaining the `keys.json` trade-off and receiving explicit user approval.
3. **Never write plaintext API keys into `config.toml` or pass secrets as CLI arguments.**
   - Use environment variables (`DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`) or `herdr-coach auth set <backend> --stdin`.

---

## Prerequisites

- Official unmodified **Herdr** (`herdr-app >= 0.1.21`) installed and started at least once so `<appHome>/layouts/main.json` exists (`~/.config/herdr-app` on macOS, Windows, and Linux; overridable via `HERDR_APP_HOME`).
- Supported first-class platforms:
  - **macOS `arm64`** (Apple Silicon; no macOS `x86_64` build in v1)
  - **Windows `x86_64`** (native ConPTY + Windows-GUI with WSL interop)

---

## 1. Install `herdr-coach`

### macOS (`arm64`) — Option A: Homebrew (Recommended)

```sh
brew install joekingshing/tap/herdr-coach
herdr-coach install --no-keys
```

### macOS (`arm64`) — Option B: One-Line Installer (`curl | sh`)

Downloads the `aarch64-apple-darwin` release archive from GitHub Releases, verifies `SHA256SUMS`, installs to `~/.local/bin/herdr-coach`, and runs `herdr-coach install --no-keys`:

```sh
curl -fsSL https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.sh | sh -s -- --no-keys
```

### Windows (`x86_64`) — PowerShell One-Line Installer (`irm | iex`)

Downloads the `x86_64-pc-windows-msvc` release archive from GitHub Releases, verifies `SHA256SUMS`, installs to `%LOCALAPPDATA%\Programs\herdr-coach\herdr-coach.exe`, adds it to user `PATH`, and runs `herdr-coach.exe install --no-keys`:

```powershell
$env:HERDR_COACH_NO_KEYS = "1"; irm https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.ps1 | iex
```

*(Optional, only after explicit user consent to edit `<appHome>/keys.json`)*:

```sh
herdr-coach install --keys
```

---

## 2. Switch Herdr to `main-coach`

If Herdr was already running during `install`, `herdr-coach install` switches the active window automatically. Otherwise, open Herdr and run:

```sh
herdr-app do layout.switch '{"name":"main-coach"}'
```

Or press `Cmd+Shift+L` (macOS) / `Ctrl+Shift+L` (Windows) inside Herdr and select **`main-coach`**.

---

## 3. Configure a Coach Backend

By default (`backend = "auto"`), **Herdr Coach** uses Antigravity CLI (`agy`, `gemini-helium` with `thought_level = "low"`, zero-tool 4-layer ACP isolation, reusing `agy login` while stripping ambient `GEMINI_API_KEY`).

To use an OpenAI-compatible **Coach Backend** instead (`deepseek`, `openai`, `gemini`, `ollama`, `llama-server`, or a custom preset in `~/.config/herdr-coach/config.toml`):

```sh
herdr-coach use deepseek
printf '%s\n' "$DEEPSEEK_API_KEY" | herdr-coach auth set deepseek --stdin
```

Or configure a local keyless server:

```sh
herdr-coach use ollama
```

---

## 4. Verify Installation

Run the zero-quota health check (verifies `<appHome>`, installed mods, `main-coach` hash, `install.js`, WSL interop on Windows, `config.toml` schema, **Coach Backend** reachability, and credential presence):

```sh
herdr-coach doctor
```

To also verify live **Coach Backend** authentication and measure TTFT (spends one minimal turn):

```sh
herdr-coach doctor --probe
```

---

## 5. Updating & Uninstalling

- **Update** (script installs): `herdr-coach update` (verifies `SHA256SUMS`, atomically replaces the binary, and runs `herdr-coach sync`).
- **Update** (Homebrew): `brew upgrade herdr-coach` (auto-syncs mods and unedited `main-coach` on the next Herdr start; run `herdr-coach sync` immediately if Herdr is already running).
- **Re-sync after manual `main-coach` edits**: `herdr-coach sync` (backs up edited `main-coach.json` to `main-coach.bak-<timestamp>` before regenerating).
- **Uninstall** (keeps `~/.config/herdr-coach/` unless `--purge` is passed):
  ```sh
  herdr-coach uninstall
  # Full removal including config.toml and secrets.toml:
  herdr-coach uninstall --purge
  ```

---

## Artifact Verification (Unsigned v1 Releases)

Every release publishes `SHA256SUMS` and GitHub Build Provenance Attestations:

```sh
gh attestation verify <downloaded-archive> --repo Joekingshing/better_english
```
