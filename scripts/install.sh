#!/usr/bin/env sh
# Universal installer for rgr (Linux x86_64/aarch64 & macOS arm64/x86_64).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.sh | sh
#   RGR_VERSION=v0.1.0 RGR_INSTALL_DIR="$HOME/.local/bin" sh install.sh

set -eu

REPO="${RGR_REPO:-mjason/rgr}"
INSTALL_DIR="${RGR_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${RGR_VERSION:-latest}"

log() {
  printf '[rgr-install] %s\n' "$*"
}

fail() {
  printf '[rgr-install] ERROR: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    fail "required command '$1' not found"
  fi
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"

  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64)   printf '%s' "x86_64-unknown-linux-gnu" ;;
        aarch64|arm64)  printf '%s' "aarch64-unknown-linux-gnu" ;;
        *) fail "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        arm64|aarch64)  printf '%s' "aarch64-apple-darwin" ;;
        x86_64|amd64)   printf '%s' "x86_64-apple-darwin" ;;
        *) fail "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    *)
      fail "unsupported OS '$os' (use scripts/install.ps1 on Windows)"
      ;;
  esac
}

resolve_version() {
  if [ "$VERSION" != "latest" ]; then
    printf '%s' "$VERSION"
    return
  fi

  # Resolve latest release tag without hitting GitHub API rate limits.
  effective_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")" \
    || fail "failed to resolve latest release for https://github.com/${REPO}"
  tag="${effective_url##*/}"
  if [ -z "$tag" ] || [ "$tag" = "releases" ] || [ "$tag" = "latest" ]; then
    fail "could not determine latest release tag from ${effective_url}"
  fi
  printf '%s' "$tag"
}

verify_sha256() {
  file="$1"
  expected="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  else
    log "warning: neither sha256sum nor shasum found; skipping checksum verification"
    return 0
  fi

  if [ "$actual" != "$expected" ]; then
    fail "checksum mismatch for $(basename "$file"): expected $expected, got $actual"
  fi
}

main() {
  need_cmd curl
  need_cmd tar

  target="$(detect_target)"
  tag="$(resolve_version)"
  archive="rgr-${tag}-${target}.tar.gz"
  base_url="https://github.com/${REPO}/releases/download/${tag}"

  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' EXIT INT TERM

  log "Downloading rgr ${tag} (${target})..."
  curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}" \
    || fail "failed to download ${base_url}/${archive}"

  if curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${tmpdir}/SHA256SUMS.txt" 2>/dev/null; then
    expected="$(grep "  ${archive}\$" "${tmpdir}/SHA256SUMS.txt" | awk '{print $1}' | head -n 1 || true)"
    if [ -n "$expected" ]; then
      verify_sha256 "${tmpdir}/${archive}" "$expected"
      log "SHA256 checksum verified."
    fi
  fi

  tar -xzf "${tmpdir}/${archive}" -C "${tmpdir}"

  bin_path="${tmpdir}/rgr"
  if [ ! -f "$bin_path" ]; then
    bin_path="$(find "$tmpdir" -maxdepth 2 -type f -name rgr | head -n 1 || true)"
  fi
  [ -n "$bin_path" ] && [ -f "$bin_path" ] || fail "archive did not contain 'rgr' binary"

  mkdir -p "$INSTALL_DIR"
  cp "$bin_path" "${INSTALL_DIR}/rgr"
  chmod 0755 "${INSTALL_DIR}/rgr"

  log "Installed rgr to ${INSTALL_DIR}/rgr"

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      log ""
      log "Add ${INSTALL_DIR} to your PATH:"
      log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac

  if "${INSTALL_DIR}/rgr" --version >/dev/null 2>&1; then
    log "$("${INSTALL_DIR}/rgr" --version)"
  fi
  log "Quick start: cd your-project && rgr init && rgr"
}

main "$@"
