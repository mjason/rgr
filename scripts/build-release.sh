#!/usr/bin/env bash
# Build official C mruby 4.1.0 + release `rgr` binary and package a distributable tarball.
#
# Usage:
#   ./scripts/build-release.sh [version] [target]
# Example:
#   ./scripts/build-release.sh v0.1.0 x86_64-unknown-linux-gnu

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${1:-v$(awk -F'"' '/^version =/{print $2; exit}' "$ROOT_DIR/Cargo.toml")}"
TARGET="${2:-$(rustc -vV | awk '/^host:/{print $2}')}"
OUT_DIR="${ROOT_DIR}/dist"

cd "$ROOT_DIR"

echo "[build-release] Building official C mruby..."
make mruby

echo "[build-release] Building rgr (${VERSION} / ${TARGET})..."
cargo build --release --locked -p rgr

mkdir -p "$OUT_DIR"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

cp "$ROOT_DIR/target/release/rgr" "$STAGE/rgr"
cp "$ROOT_DIR/README.md" "$STAGE/README.md"
[ -f "$ROOT_DIR/LICENSE" ] && cp "$ROOT_DIR/LICENSE" "$STAGE/LICENSE"

ARCHIVE="rgr-${VERSION}-${TARGET}.tar.gz"
tar -C "$STAGE" -czf "${OUT_DIR}/${ARCHIVE}" .

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum "$ARCHIVE" > "${ARCHIVE}.sha256")
elif command -v shasum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && shasum -a 256 "$ARCHIVE" > "${ARCHIVE}.sha256")
fi

echo "[build-release] Created ${OUT_DIR}/${ARCHIVE}"
ls -lh "${OUT_DIR}/${ARCHIVE}"
