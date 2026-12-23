#!/bin/sh
# One-line macOS arm64 installer for herdr-coach (Companion Daemon + embedded Herdr Mod Pack).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.sh | sh -s -- --no-keys
#
# Environment overrides (optional; also used for hermetic testing):
#   HERDR_COACH_VERSION           Pin a release tag (e.g. v0.1.0); defaults to latest GitHub Release
#   HERDR_COACH_INSTALL_DIR       Binary destination directory (default: ~/.local/bin)
#   HERDR_COACH_RELEASES_API_URL  Override GitHub Releases JSON API URL
#   HERDR_COACH_NO_KEYS=1         Pass --no-keys to `herdr-coach install` (skip keys.json changes)
set -eu

REPO="${HERDR_COACH_REPO:-Joekingshing/better_english}"
INSTALL_DIR="${HERDR_COACH_INSTALL_DIR:-${HOME}/.local/bin}"

say() {
  printf '%s\n' "$*"
}

fail() {
  printf 'herdr-coach installer error: %s\n' "$*" >&2
  exit 1
}

need() {
  command -v "$1" >/dev/null 2>&1 || fail "required tool not found: $1"
}

fetch_url() {
  _url="$1"
  _dest="$2"
  _accept="${3:-}"
  case "$_url" in
    http://127.0.0.1* | http://localhost* | http://\[::1\]*)
      if [ -n "$_accept" ]; then
        curl -fsSL --noproxy '127.0.0.1,localhost,::1' -H "Accept: $_accept" "$_url" -o "$_dest"
      else
        curl -fsSL --noproxy '127.0.0.1,localhost,::1' "$_url" -o "$_dest"
      fi
      ;;
    *)
      if [ -n "$_accept" ]; then
        curl -fsSL -H "Accept: $_accept" "$_url" -o "$_dest"
      else
        curl -fsSL "$_url" -o "$_dest"
      fi
      ;;
  esac
}

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{ print tolower($1) }'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{ print tolower($1) }'
  else
    fail "neither shasum nor sha256sum is available to verify SHA256SUMS"
  fi
}

extract_download_urls() {
  # Extract all browser_download_url values from minified or pretty-printed JSON without jq.
  tr '\r\n' '  ' < "$1" | awk '
    {
      s = $0
      while (match(s, /"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]+"/)) {
        chunk = substr(s, RSTART, RLENGTH)
        sub(/^"browser_download_url"[[:space:]]*:[[:space:]]*"/, "", chunk)
        sub(/"$/, "", chunk)
        print chunk
        s = substr(s, RSTART + RLENGTH)
      }
    }
  '
}

resolve_target() {
  if [ -n "${HERDR_COACH_TARGET:-}" ]; then
    case "$HERDR_COACH_TARGET" in
      x86_64-apple-darwin)
        fail "macOS x86_64 is not supported in v1 (Herdr ships Apple Silicon arm64 only)."
        ;;
      *)
        printf '%s' "$HERDR_COACH_TARGET"
        return 0
        ;;
    esac
  fi

  _os="${HERDR_COACH_TEST_OS:-$(uname -s)}"
  _arch="${HERDR_COACH_TEST_ARCH:-$(uname -m)}"

  case "$_os" in
    Darwin)
      if [ "$_arch" = "x86_64" ] && [ -z "${HERDR_COACH_TEST_ARCH:-}" ]; then
        # Detect Apple Silicon running under Rosetta 2.
        if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = "1" ] ||
           [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = "1" ]; then
          _arch="arm64"
        fi
      fi
      case "$_arch" in
        arm64 | aarch64)
          printf 'aarch64-apple-darwin'
          ;;
        x86_64 | amd64)
          fail "macOS x86_64 is not supported in v1 (Herdr ships Apple Silicon arm64 only)."
          ;;
        *)
          fail "unsupported macOS architecture: $_arch (macOS arm64 only)"
          ;;
      esac
      ;;
    Linux)
      case "$_arch" in
        x86_64 | amd64)
          say "Note: Linux x86_64 builds are unsupported in v1." >&2
          printf 'x86_64-unknown-linux-gnu'
          ;;
        *)
          fail "unsupported Linux architecture: $_arch"
          ;;
      esac
      ;;
    MINGW* | MSYS* | CYGWIN*)
      fail "this installer is for macOS (arm64); on Windows PowerShell run: irm https://raw.githubusercontent.com/${REPO}/main/scripts/install.ps1 | iex"
      ;;
    *)
      fail "unsupported operating system: $_os"
      ;;
  esac
}

lookup_expected_sha256() {
  _sums_file="$1"
  _asset_name="$2"
  awk -v want="$_asset_name" '
    /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
    {
      hash = tolower($1)
      # Rebuild filename portion after first field and leading whitespace / optional * / ./
      line = $0
      sub(/^[[:space:]]*[^[:space:]]+[[:space:]]+/, "", line)
      sub(/^\*/, "", line)
      sub(/^\.\//, "", line)
      sub(/[[:space:]]*$/, "", line)
      if (line == want && hash ~ /^[0-9a-f]{64}$/) {
        print hash
        exit 0
      }
    }
  ' "$_sums_file"
}

main() {
  TARGET="$(resolve_target)"

  need curl
  need tar
  need awk

  if [ -n "${HERDR_COACH_RELEASES_API_URL:-}" ]; then
    API_URL="$HERDR_COACH_RELEASES_API_URL"
  elif [ -n "${HERDR_COACH_VERSION:-}" ]; then
    case "$HERDR_COACH_VERSION" in
      v*) TAG="$HERDR_COACH_VERSION" ;;
      *) TAG="v$HERDR_COACH_VERSION" ;;
    esac
    API_URL="https://api.github.com/repos/${REPO}/releases/tags/${TAG}"
  else
    API_URL="https://api.github.com/repos/${REPO}/releases/latest"
  fi

  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/herdr-coach-install.XXXXXX")"
  trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

  say "Fetching herdr-coach release metadata (${TARGET})..."
  RELEASE_JSON="${TMP_DIR}/release.json"
  fetch_url "$API_URL" "$RELEASE_JSON" "application/vnd.github+json" ||
    fail "failed to fetch release metadata from $API_URL"

  URLS_FILE="${TMP_DIR}/urls.txt"
  extract_download_urls "$RELEASE_JSON" > "$URLS_FILE"

  # Prefer .tar.gz / .tgz release archive for target; fall back to direct binary if published.
  ASSET_URL="$(awk -v tgt="$TARGET" '
    {
      base = $0
      sub(/\?.*$/, "", base)
      sub(/^.*\//, "", base)
      low = tolower(base)
      if (low == "sha256sums" || low ~ /\.(sha256|sig|asc|txt|json)$/) next
      if (index(base, tgt) > 0 && (low ~ /\.tar\.gz$/ || low ~ /\.tgz$/)) {
        print $0
        exit 0
      }
    }
  ' "$URLS_FILE")"

  if [ -z "$ASSET_URL" ]; then
    ASSET_URL="$(awk -v tgt="$TARGET" '
      {
        base = $0
        sub(/\?.*$/, "", base)
        sub(/^.*\//, "", base)
        low = tolower(base)
        if (low == "sha256sums" || low ~ /\.(sha256|sig|asc|txt|json|zip)$/) next
        if (index(base, tgt) > 0) {
          print $0
          exit 0
        }
      }
    ' "$URLS_FILE")"
  fi

  [ -n "$ASSET_URL" ] || fail "release metadata does not include an artifact for target '${TARGET}'"

  SUMS_URL="$(awk '
    {
      base = $0
      sub(/\?.*$/, "", base)
      sub(/^.*\//, "", base)
      if (base == "SHA256SUMS") {
        print $0
        exit 0
      }
    }
  ' "$URLS_FILE")"

  [ -n "$SUMS_URL" ] || fail "release metadata is missing required SHA256SUMS asset"

  ASSET_NAME="$(printf '%s' "$ASSET_URL" | sed 's/?.*$//; s|^.*/||')"
  ASSET_PATH="${TMP_DIR}/${ASSET_NAME}"
  SUMS_PATH="${TMP_DIR}/SHA256SUMS"

  say "Downloading ${ASSET_NAME} and SHA256SUMS..."
  fetch_url "$SUMS_URL" "$SUMS_PATH" || fail "failed to download SHA256SUMS from $SUMS_URL"
  fetch_url "$ASSET_URL" "$ASSET_PATH" || fail "failed to download ${ASSET_NAME} from $ASSET_URL"

  EXPECTED_SHA="$(lookup_expected_sha256 "$SUMS_PATH" "$ASSET_NAME")"
  [ -n "$EXPECTED_SHA" ] ||
    fail "SHA256SUMS does not contain a valid checksum entry for '${ASSET_NAME}'"

  ACTUAL_SHA="$(sha256_file "$ASSET_PATH")"
  if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    fail "SHA256 checksum mismatch for '${ASSET_NAME}' (expected ${EXPECTED_SHA}, got ${ACTUAL_SHA})"
  fi
  say "Verified SHA256 checksum for ${ASSET_NAME}."

  case "$ASSET_NAME" in
    *.tar.gz | *.tgz)
      EXTRACT_DIR="${TMP_DIR}/extract"
      mkdir -p "$EXTRACT_DIR"
      tar -xzf "$ASSET_PATH" -C "$EXTRACT_DIR" || fail "failed to extract ${ASSET_NAME}"
      STAGED_BIN="$(find "$EXTRACT_DIR" -type f -name 'herdr-coach' | head -n 1)"
      [ -n "$STAGED_BIN" ] || fail "archive '${ASSET_NAME}' did not contain a 'herdr-coach' binary"
      ;;
    *)
      STAGED_BIN="$ASSET_PATH"
      ;;
  esac

  mkdir -p "$INSTALL_DIR"
  INSTALL_BIN="${INSTALL_DIR}/herdr-coach"
  TMP_BIN="${INSTALL_DIR}/.herdr-coach.tmp.$$"
  cp "$STAGED_BIN" "$TMP_BIN"
  chmod 0755 "$TMP_BIN"
  mv -f "$TMP_BIN" "$INSTALL_BIN"

  say "Installed herdr-coach to ${INSTALL_BIN}."
  case ":${PATH:-}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      say "Note: ${INSTALL_DIR} is not currently on PATH. Add it to your shell profile (e.g. export PATH=\"${INSTALL_DIR}:\$PATH\")."
      ;;
  esac

  if [ "${HERDR_COACH_NO_KEYS:-}" = "1" ]; then
    HAS_NO_KEYS=0
    for arg in "$@"; do
      if [ "$arg" = "--no-keys" ] || [ "$arg" = "--keys" ]; then
        HAS_NO_KEYS=1
        break
      fi
    done
    if [ "$HAS_NO_KEYS" = "0" ]; then
      set -- "$@" --no-keys
    fi
  fi

  say "Running: ${INSTALL_BIN} install $*"
  "$INSTALL_BIN" install "$@"
}

main "$@"
