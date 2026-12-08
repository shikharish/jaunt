#!/bin/sh
# Install jaunt (prebuilt binary for macOS and Linux, no Rust toolchain required).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh -s -- --with-skill
#
# Options:
#   --with-skill             Also install the jaunt agent skill (~/.agents/skills/jaunt/SKILL.md)
#   --dir <path>             Install directory (default: $JAUNT_INSTALL_DIR or ~/.local/bin)
#   --version <tag>          Release tag to install, e.g. v0.1.0 (default: $JAUNT_VERSION or latest)
#   --insecure-skip-checksum Skip SHA-256 verification (not recommended)
#   -h, --help               Show this help message
set -eu

REPO="shikharish/jaunt"
INSTALL_DIR="${JAUNT_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${JAUNT_VERSION:-}"
WITH_SKILL=0
SKIP_CHECKSUM=0

usage() {
  cat <<'EOF'
Install jaunt (prebuilt binary for macOS and Linux).

Usage:
  install.sh [--with-skill] [--dir <path>] [--version <tag>] [--insecure-skip-checksum]

Options:
  --with-skill             Also install the jaunt agent skill (~/.agents/skills/jaunt/SKILL.md)
  --dir <path>             Install directory (default: ~/.local/bin)
  --version <tag>          Specific release tag, e.g. v0.1.0 (default: latest)
  --insecure-skip-checksum Skip SHA-256 checksum verification
  -h, --help               Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --with-skill)
      WITH_SKILL=1
      shift
      ;;
    --dir)
      if [ "$#" -lt 2 ]; then
        echo "error: --dir requires a path" >&2
        exit 1
      fi
      INSTALL_DIR="$2"
      shift 2
      ;;
    --version)
      if [ "$#" -lt 2 ]; then
        echo "error: --version requires a tag (e.g. v0.1.0)" >&2
        exit 1
      fi
      VERSION="$2"
      shift 2
      ;;
    --insecure-skip-checksum)
      SKIP_CHECKSUM=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option '$1' (run with --help)" >&2
      exit 1
      ;;
  esac
done

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "aarch64-apple-darwin" ;;
        x86_64|amd64)  echo "x86_64-apple-darwin" ;;
        *)
          echo "error: unsupported macOS architecture '$arch'" >&2
          exit 1
          ;;
      esac
      ;;
    Linux)
      case "$arch" in
        aarch64|arm64) echo "aarch64-unknown-linux-musl" ;;
        x86_64|amd64)  echo "x86_64-unknown-linux-musl" ;;
        *)
          echo "error: unsupported Linux architecture '$arch'" >&2
          exit 1
          ;;
      esac
      ;;
    *)
      echo "error: unsupported OS '$os'. Install with Rust instead: cargo install --git https://github.com/$REPO" >&2
      exit 1
      ;;
  esac
}

download() {
  url="$1"
  out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url" -o "$out"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$out" "$url"
  else
    echo "error: need curl or wget to download jaunt" >&2
    exit 1
  fi
}

sha256_file() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
  else
    return 1
  fi
}

TARGET="$(detect_target)"
ARCHIVE="jaunt-${TARGET}.tar.gz"

if [ -n "${JAUNT_DOWNLOAD_BASE:-}" ]; then
  BASE_URL="${JAUNT_DOWNLOAD_BASE%/}"
elif [ -n "$VERSION" ]; then
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
else
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/jaunt-install.XXXXXX")"
STAGE_BIN=""
cleanup() {
  rm -rf "$TMP_DIR"
  if [ -n "$STAGE_BIN" ]; then
    rm -f "$STAGE_BIN"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "Downloading ${ARCHIVE}..."
if ! download "${BASE_URL}/${ARCHIVE}" "${TMP_DIR}/${ARCHIVE}"; then
  echo "error: failed to download ${BASE_URL}/${ARCHIVE}" >&2
  if command -v cargo >/dev/null 2>&1; then
    echo "hint: you can also install from source with: cargo install --git https://github.com/${REPO}" >&2
  fi
  exit 1
fi

if [ "$SKIP_CHECKSUM" -eq 0 ]; then
  if ! download "${BASE_URL}/checksums.txt" "${TMP_DIR}/checksums.txt"; then
    echo "error: failed to download ${BASE_URL}/checksums.txt (pass --insecure-skip-checksum to bypass)" >&2
    exit 1
  fi
  expected="$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) || $2 == ("./" f) { print tolower($1); exit }' "${TMP_DIR}/checksums.txt")"
  case "$expected" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;;
    *)
      echo "error: checksums.txt does not contain a valid SHA-256 entry for ${ARCHIVE}" >&2
      exit 1
      ;;
  esac
  if ! actual="$(sha256_file "${TMP_DIR}/${ARCHIVE}")"; then
    echo "error: need sha256sum, shasum, or openssl to verify SHA-256 (pass --insecure-skip-checksum to bypass)" >&2
    exit 1
  fi
  if [ "$expected" != "$actual" ]; then
    echo "error: SHA256 mismatch for ${ARCHIVE}" >&2
    echo "  expected: $expected" >&2
    echo "  actual:   $actual" >&2
    exit 1
  fi
  echo "Checksum verified."
else
  echo "warning: skipped SHA-256 checksum verification (--insecure-skip-checksum)" >&2
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "$TMP_DIR"
BIN_SRC="${TMP_DIR}/jaunt-${TARGET}/jaunt"
if [ ! -f "$BIN_SRC" ]; then
  BIN_SRC="${TMP_DIR}/jaunt"
fi
if [ ! -f "$BIN_SRC" ]; then
  echo "error: jaunt binary not found inside ${ARCHIVE}" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
STAGE_BIN="${INSTALL_DIR}/.jaunt.tmp.$$"
cp "$BIN_SRC" "$STAGE_BIN"
chmod +x "$STAGE_BIN"
mv -f "$STAGE_BIN" "${INSTALL_DIR}/jaunt"
STAGE_BIN=""

echo "Installed: ${INSTALL_DIR}/jaunt ($("${INSTALL_DIR}/jaunt" --version))"

if [ "$WITH_SKILL" -eq 1 ]; then
  SKILL_SRC="${TMP_DIR}/jaunt-${TARGET}/SKILL.md"
  if [ ! -f "$SKILL_SRC" ]; then
    SKILL_SRC="${TMP_DIR}/SKILL.md"
  fi
  if [ ! -f "$SKILL_SRC" ]; then
    echo "error: --with-skill requested, but SKILL.md was not found inside ${ARCHIVE}" >&2
    exit 1
  fi
  SKILL_DIR="${HOME}/.agents/skills/jaunt"
  mkdir -p "$SKILL_DIR"
  cp "$SKILL_SRC" "${SKILL_DIR}/SKILL.md"
  echo "Installed agent skill: ${SKILL_DIR}/SKILL.md"
  if [ -d "${HOME}/.claude" ]; then
    CLAUDE_SKILL_DIR="${HOME}/.claude/skills/jaunt"
    mkdir -p "$CLAUDE_SKILL_DIR"
    cp "$SKILL_SRC" "${CLAUDE_SKILL_DIR}/SKILL.md"
    echo "Installed Claude Code skill: ${CLAUDE_SKILL_DIR}/SKILL.md"
  fi
  if [ -d "${HOME}/.codex" ]; then
    CODEX_SKILL_DIR="${HOME}/.codex/skills/jaunt"
    mkdir -p "$CODEX_SKILL_DIR"
    cp "$SKILL_SRC" "${CODEX_SKILL_DIR}/SKILL.md"
    echo "Installed Codex skill: ${CODEX_SKILL_DIR}/SKILL.md"
  fi
fi

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Add ${INSTALL_DIR} to your PATH to run 'jaunt' directly:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

echo ""
echo "Next: run 'jaunt doctor' or 'jaunt to <claude|codex|pi|opencode|agy>' inside a repo."
