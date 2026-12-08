#!/bin/sh
# Install jaunt (prebuilt binary for macOS and Linux, no Rust toolchain required).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh -s -- --with-skill
#
# Options:
#   --with-skill      Also install the jaunt agent skill (~/.agents/skills/jaunt/SKILL.md)
#   --dir <path>      Install directory (default: $JAUNT_INSTALL_DIR or ~/.local/bin)
#   --version <tag>   Release tag to install, e.g. v0.1.0 (default: $JAUNT_VERSION or latest)
#   -h, --help        Show this help message
set -eu

REPO="shikharish/jaunt"
INSTALL_DIR="${JAUNT_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${JAUNT_VERSION:-}"
WITH_SKILL=0

usage() {
  cat <<'EOF'
Install jaunt (prebuilt binary for macOS and Linux).

Usage:
  install.sh [--with-skill] [--dir <path>] [--version <tag>]

Options:
  --with-skill      Also install the jaunt agent skill (~/.agents/skills/jaunt/SKILL.md)
  --dir <path>      Install directory (default: ~/.local/bin)
  --version <tag>   Specific release tag, e.g. v0.1.0 (default: latest)
  -h, --help        Show this help message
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
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    echo ""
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
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

echo "Downloading ${ARCHIVE}..."
if ! download "${BASE_URL}/${ARCHIVE}" "${TMP_DIR}/${ARCHIVE}"; then
  echo "error: failed to download ${BASE_URL}/${ARCHIVE}" >&2
  if command -v cargo >/dev/null 2>&1; then
    echo "hint: you can also install from source with: cargo install --git https://github.com/${REPO}" >&2
  fi
  exit 1
fi

if download "${BASE_URL}/checksums.txt" "${TMP_DIR}/checksums.txt" 2>/dev/null; then
  expected="$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) { print $1; exit }' "${TMP_DIR}/checksums.txt")"
  actual="$(sha256_file "${TMP_DIR}/${ARCHIVE}")"
  if [ -n "$expected" ] && [ -n "$actual" ]; then
    if [ "$expected" != "$actual" ]; then
      echo "error: SHA256 mismatch for ${ARCHIVE}" >&2
      echo "  expected: $expected" >&2
      echo "  actual:   $actual" >&2
      exit 1
    fi
    echo "Checksum verified."
  fi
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
chmod +x "$BIN_SRC"
mv -f "$BIN_SRC" "${INSTALL_DIR}/jaunt"

echo "Installed: ${INSTALL_DIR}/jaunt ($("${INSTALL_DIR}/jaunt" --version))"

if [ "$WITH_SKILL" -eq 1 ]; then
  SKILL_SRC="${TMP_DIR}/jaunt-${TARGET}/SKILL.md"
  if [ -f "$SKILL_SRC" ]; then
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
