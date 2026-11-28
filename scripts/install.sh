#!/bin/sh
# ForgeTrain installer for Linux.
#   curl -fsSL https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.sh | sh
# Options (environment variables):
#   FORGETRAIN_VERSION=v0.1.0       install a specific release (default: latest)
#   FORGETRAIN_INSTALL_DIR=/path    install directory (default: ~/.local/bin)
#   FORGETRAIN_DOWNLOAD_BASE=URL    download from a mirror instead of GitHub Releases
set -eu

REPO="Edoldin/ForgeTrain"
VERSION="${FORGETRAIN_VERSION:-latest}"
DEST="${FORGETRAIN_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64 | Linux-amd64) ASSET="forgetrain-linux-x86_64" ;;
  *) fail "no prebuilt binary for $(uname -s) $(uname -m); build from source with: cargo install --git https://github.com/$REPO" ;;
esac

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT INT TERM

# Running from an extracted release archive: install the bundled binary.
HERE=$(cd "$(dirname "$0")" 2>/dev/null && pwd || echo "")
case "$0" in
  *install.sh) [ -n "$HERE" ] && [ -x "$HERE/forgetrain" ] && SRC="$HERE/forgetrain" ;;
esac

if [ -z "${SRC:-}" ]; then
  if [ -n "${FORGETRAIN_DOWNLOAD_BASE:-}" ]; then
    BASE="$FORGETRAIN_DOWNLOAD_BASE"
  elif [ "$VERSION" = "latest" ]; then
    BASE="https://github.com/$REPO/releases/latest/download"
  else
    BASE="https://github.com/$REPO/releases/download/$VERSION"
  fi
  if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
  elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
  else
    fail "curl or wget is required"
  fi
  say "Downloading $ASSET ($VERSION)..."
  fetch "$BASE/$ASSET.tar.gz" "$TMP/$ASSET.tar.gz" || fail "download failed: $BASE/$ASSET.tar.gz"
  if fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" 2>/dev/null && command -v sha256sum >/dev/null 2>&1; then
    (cd "$TMP" && grep " $ASSET.tar.gz\$" SHA256SUMS | sha256sum -c - >/dev/null) || fail "checksum verification failed"
    say "Checksum verified."
  fi
  tar -xzf "$TMP/$ASSET.tar.gz" -C "$TMP"
  SRC="$TMP/$ASSET/forgetrain"
fi

mkdir -p "$DEST"
cp "$SRC" "$DEST/forgetrain.new"
chmod 755 "$DEST/forgetrain.new"
mv -f "$DEST/forgetrain.new" "$DEST/forgetrain"
say "Installed $("$DEST/forgetrain" --version) to $DEST/forgetrain"

case ":$PATH:" in
  *":$DEST:"*) ;;
  *) say ""
     say "$DEST is not on your PATH. Add it with:"
     say "  echo 'export PATH=\"$DEST:\$PATH\"' >> ~/.profile && . ~/.profile" ;;
esac

command -v git >/dev/null 2>&1 || say "warning: git is required but was not found."
if ! command -v claude >/dev/null 2>&1 && ! command -v codex >/dev/null 2>&1; then
  say "note: install an agent CLI, e.g. 'npm install -g @anthropic-ai/claude-code' (or Codex)."
fi

say ""
say "Get started inside a git repository:"
say "  forgetrain init && forgetrain doctor"
say "  forgetrain serve --detach && forgetrain open"
