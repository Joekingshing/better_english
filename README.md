# Herdr Coach (`herdr-coach`)

A zero-fork bilingual English companion for software engineers working with terminal **Coding Agents** (`agy`, Claude Code, OpenAI Codex CLI, etc.) inside official unmodified [Herdr](https://herdr.dev) (`>= 0.1.21`).

![Herdr Coach Split Prompt Coaching and Selection Lookup preview](preview.png)

## Core Workflows

1. **Prompt Coaching** (`coach-composer` docked bottom block in layout `main-coach`):
   - Fold-to-rail (`34 px` ↔ `216 px`) split composer with native GPUI `TextareaState` and CJK IME support.
   - `Enter` coaches your **Prompt Draft** (returning `✓ Natural / Ready` or 1 concise idiomatic rewrite, inline `中文 → English` chips, and `0–2` concise Chinese notes); `Enter` × 2 (`↵↵`, `600 ms`) accepts and injects cleanly with `200 ms` `PASTE_GAP` and clipboard restore; `Tab` applies to edit; `Cmd/Ctrl+Enter` sends raw even if the **Coach Backend** is unavailable.
   - Three-tier non-prose protection: Tier-1 instant passthrough (`/cmd`, `!shell`, URLs, paths, code blocks), Tier-2 lossless `{{CODE_N}}`/`{{TRACE_N}}` masking with preview pills, Tier-3 inline token verification and trailing-space completion-popup guard.
2. **Selection Lookup** (`coach-lookup` non-modal `OverlayKind::Window`):
   - Highlight English text in any terminal pane (`250 ms` settle; `Shift`+drag in fullscreen mouse-tracking **Coding Agents**) for an automatic Chinese-first explanation anchored next to the selection (with Flip-Above Strategy A near the bottom edge).
   - Zero clipboard access (`terminalRows()`), zero focus steal, zero `Esc` interception, and silent skip rules for code/URLs/paths/select-all.

## Install

> For automated / Coding Agent installs (defaulting to `--no-keys` and requiring user consent before modifying `keys.json`), see [`RECIPE.md`](RECIPE.md).

### macOS (`arm64`)

```sh
# Homebrew (recommended)
brew install joekingshing/tap/herdr-coach
herdr-coach install

# Or one-line script (downloads GitHub Release, verifies SHA256SUMS, installs to ~/.local/bin/herdr-coach)
curl -fsSL https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.sh | sh
```

### Windows (`x86_64`)

```powershell
# PowerShell one-line script (verifies SHA256SUMS, installs to %LOCALAPPDATA%\Programs\herdr-coach\, updates user PATH)
irm https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.ps1 | iex
```

### Verify Release Provenance

v1 binaries are unsigned and ship with `SHA256SUMS` plus GitHub Build Provenance Attestations:

```sh
gh attestation verify <release-archive> --repo Joekingshing/better_english
```

## Coach Backends & CLI

| Command | Purpose |
| --- | --- |
| `herdr-coach install [--keys \| --no-keys]` | Transactionally install embedded mods and `main-coach` layout |
| `herdr-coach sync` | Refresh embedded mods and regenerate `main-coach` (backs up manual edits) |
| `herdr-coach use <backend>` | Switch **Coach Backend** (`antigravity`, `deepseek`, `openai`, `gemini`, `ollama`, `llama-server`, or custom) |
| `herdr-coach auth set <name> --stdin` | Store BYOK credentials in `~/.config/herdr-coach/secrets.toml` (`0600` Unix / DPAPI Windows) |
| `herdr-coach doctor [--probe]` | Health check (zero-quota by default; `--probe` tests live auth & TTFT) |
| `herdr-coach update` | Verify `SHA256SUMS`, atomically self-update, and run `sync` |
| `herdr-coach uninstall [--purge]` | Cleanly remove mods, unedited `main-coach`, script binary, and Windows `PATH` entry |

## Documentation

- Agent install recipe (`herdr.dev/mods`): [`RECIPE.md`](RECIPE.md)
- Canonical v1 MVP technical specification: [`docs/spec/mvp.md`](docs/spec/mvp.md)
- Domain glossary: [`GLOSSARY.md`](GLOSSARY.md)
- Architecture Decision Records: [`docs/adr/`](docs/adr/)
- Developer operations & release runbook: [`.agents/skills/herdr-coach-dev/SKILL.md`](.agents/skills/herdr-coach-dev/SKILL.md)
