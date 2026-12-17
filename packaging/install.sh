#!/bin/sh
set -eu

REPO="zensMI/conduit"
BINARY_NAME="conduit"
INSTALL_DIR="${CONDUIT_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${CONDUIT_VERSION:-latest}"

log() {
  printf '%s\n' "[conduit-install] $*"
}

err() {
  printf '%s\n' "[conduit-install] ERROR: $*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "Required command not found: $1"
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"

  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) printf 'x86_64-unknown-linux-gnu' ;;
        aarch64|arm64) printf 'aarch64-unknown-linux-gnu' ;;
        *) err "Unsupported Linux architecture: $arch" ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        x86_64) printf 'x86_64-apple-darwin' ;;
        arm64|aarch64) printf 'aarch64-apple-darwin' ;;
        *) err "Unsupported macOS architecture: $arch" ;;
      esac
      ;;
    *)
      err "Unsupported operating system: $os (use install.ps1 on Windows)"
      ;;
  esac
}

verify_checksum() {
  archive_path="$1"
  archive_name="$2"
  checksums_path="$3"

  [ -f "$checksums_path" ] || return 0

  expected="$(awk -v file="$archive_name" '$2 == file || $2 == ("*" file) { print $1; exit }' "$checksums_path")"
  [ -n "$expected" ] || return 0

  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive_path" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$archive_path" | awk '{print $1}')"
  else
    log "Warning: neither sha256sum nor shasum found; skipping checksum verification."
    return 0
  fi

  if [ "$expected" != "$actual" ]; then
    err "Checksum mismatch for $archive_name (expected $expected, got $actual)"
  fi
  log "SHA-256 checksum verified."
}

main() {
  need_cmd curl
  need_cmd tar

  target="$(detect_target)"
  archive="${BINARY_NAME}-${target}.tar.gz"

  if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    case "$VERSION" in
      v*) tag="$VERSION" ;;
      *) tag="v${VERSION}" ;;
    esac
    base_url="https://github.com/${REPO}/releases/download/${tag}"
  fi

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' EXIT INT TERM

  log "Downloading ${archive} (${VERSION})..."
  curl -fsSL "${base_url}/${archive}" -o "${tmp_dir}/${archive}" \
    || err "Failed to download ${base_url}/${archive}"

  if curl -fsSL "${base_url}/checksums.txt" -o "${tmp_dir}/checksums.txt" 2>/dev/null; then
    verify_checksum "${tmp_dir}/${archive}" "$archive" "${tmp_dir}/checksums.txt"
  fi

  tar -xzf "${tmp_dir}/${archive}" -C "$tmp_dir"
  [ -f "${tmp_dir}/${BINARY_NAME}" ] || err "Archive did not contain '${BINARY_NAME}'"

  mkdir -p "$INSTALL_DIR"
  install -m 755 "${tmp_dir}/${BINARY_NAME}" "${INSTALL_DIR}/${BINARY_NAME}"

  log "Installed ${BINARY_NAME} to ${INSTALL_DIR}/${BINARY_NAME}"
  "${INSTALL_DIR}/${BINARY_NAME}" --version || true

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      log "Add ${INSTALL_DIR} to your PATH:"
      log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac
}

main "$@"
