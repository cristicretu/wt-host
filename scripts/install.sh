#!/usr/bin/env sh
set -eu

REPO="${WT_HOST_GITHUB_REPO:-cristicretu/wt-host}"
VERSION="${WT_HOST_VERSION:-latest}"
INSTALL_DIR="${WT_HOST_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  Linux-x86_64)  TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "wt-host: unsupported platform $OS-$ARCH" >&2
    exit 1
    ;;
esac

ASSET="wt-host-${TARGET}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
else
  URL="https://github.com/${REPO}/releases/download/v${VERSION#v}/${ASSET}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${URL}..."
curl -fsSL "$URL" -o "${TMP_DIR}/${ASSET}"
tar -xzf "${TMP_DIR}/${ASSET}" -C "$TMP_DIR"

mkdir -p "$INSTALL_DIR"
install -m 755 "${TMP_DIR}/wt-host" "${INSTALL_DIR}/wt-host"

echo "Installed wt-host to ${INSTALL_DIR}/wt-host"
echo "Run one-time setup (CA trust + daemon LaunchAgent + agent skills):"
echo "  wt-host setup"
