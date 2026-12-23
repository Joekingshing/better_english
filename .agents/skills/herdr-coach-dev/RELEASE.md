# Releasing `herdr-coach`

Release procedure for `herdr-coach` ([ADR-0003](../../../docs/adr/0003-self-contained-binary-with-auto-synced-cloned-layout.md)). Inspect `.github/workflows/` and `Cargo.toml` for exact job names and version fields.

## 1. Pre-Release Gate

1. **Green `main`**: confirm every verification gate in [SKILL.md](SKILL.md) passes (`cargo test`, `tsc --noEmit`, `herdr-app check` on both mods, and sandboxed `herdr-coach doctor`).
2. **Minimum supported Herdr version**: confirm the declared minimum Herdr version constant (shared with the mods' `updates().app.version` check; no upper bound) matches the oldest Herdr release compatible with current mod APIs.
3. **Protocol version**: confirm `protocol_version` matches between the Rust **Companion Daemon** and embedded TypeScript mods.
4. **`herdr.dev/mods` metadata**: confirm `RECIPE.md` (documenting `--no-keys` agent default and explicit user consent before editing `keys.json`), `preview.png`, and the GitHub repo topic `herdr-mod` are current.
5. **Version bump**: update the semver version in `Cargo.toml` (and mod manifest if versioned), commit to `main`, and wait for CI checks to pass.

## 2. Tag & CI Matrix

Push an annotated semver tag from the verified `main` commit:

```sh
git tag -a vX.Y.Z -m "vX.Y.Z"
git push origin vX.Y.Z
```

Watch the release workflow until all three matrix targets finish green:

| Runner | Target | Tier | Notes |
| --- | --- | --- | --- |
| `macos-14` | `aarch64-apple-darwin` | First-class | Herdr ships macOS `arm64` only; no macOS `x86_64` artifact |
| `windows-latest` | `x86_64-pc-windows-msvc` | First-class | Unsigned in v1; native ConPTY + best-effort WSL interop |
| `ubuntu-latest` | `x86_64-unknown-linux-gnu` | Built (unsupported in v1) | Kept green in CI |

Verify each matrix job runs the embedded-mod build order (bundle mods → `tsc --noEmit` → `cargo build --release`) so every binary embeds the tagged mod bundles.

## 3. Checksums, Attestations & Install Scripts

GitHub Releases is the sole artifact source (v1 binaries are unsigned). After the release workflow publishes:

1. **Verify assets**: confirm the GitHub Release for `vX.Y.Z` contains all target archives/binaries and `SHA256SUMS`.
2. **Verify checksums and build provenance attestations**:
   ```sh
   gh release download vX.Y.Z --repo Joekingshing/better_english --dir /tmp/herdr-coach-rel
   (cd /tmp/herdr-coach-rel && shasum -a 256 -c SHA256SUMS)
   gh attestation verify /tmp/herdr-coach-rel/<artifact> --repo Joekingshing/better_english
   ```
3. **Smoke-test install scripts**: verify the one-line scripts (`curl | sh` installing to `~/.local/bin/herdr-coach` on macOS; `irm | iex` installing to `%LOCALAPPDATA%\Programs\herdr-coach\herdr-coach.exe` and user `PATH` on Windows) resolve `vX.Y.Z` and pass checksum verification. Run any local install smoke test against sandboxed `HERDR_APP_HOME` and `HERDR_COACH_HOME`.

## 4. Homebrew Tap Bump (`joekingshing/tap/herdr-coach`)

1. Confirm the `herdr-coach` formula in `joekingshing/tap` points to the `vX.Y.Z` macOS `arm64` GitHub Release URL and matches its SHA256 in `SHA256SUMS` (merge the automated tap-bump PR or push the formula update directly).
2. On macOS `arm64`, verify the upgrade path (`brew update && brew upgrade herdr-coach`), confirming `herdr-coach --version` reports `X.Y.Z`, automatic `herdr-coach sync` succeeds, and `herdr-coach doctor` exits clean.
   - Note: `brew uninstall --zap herdr-app` removes `<appHome>` and installed mods; `herdr-coach doctor` flags this and `herdr-coach install` restores them.

## 5. Self-Update Check

Confirm GitHub Releases reports `vX.Y.Z` as the latest release so the **Companion Daemon**'s daily release check surfaces the update badge and `herdr-coach update` (which automatically runs `sync` after replacing the binary) upgrades cleanly.

**Done when:** annotated tag `vX.Y.Z` is pushed, all three CI matrix targets succeed, `SHA256SUMS` and `gh attestation verify` pass on published artifacts, `joekingshing/tap/herdr-coach` points to `vX.Y.Z` with matching SHA256, and the declared minimum supported Herdr version and `RECIPE.md` are verified.
