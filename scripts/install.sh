#!/usr/bin/env bash
set -euo pipefail

REPO="${TOMO_REPO:-opentomo/tomo}"
VERSION="${TOMO_VERSION:-latest}"
INSTALL_DIR="${TOMO_INSTALL_DIR:-}"
DRY_RUN=0

usage() {
  cat <<'EOF'
Tomo (dicom-lance) CLI Installer

Usage:
  install.sh [--version <tag>] [--install-dir <dir>] [--dry-run] [-h|--help]

Options:
  --version <tag>       Release tag to install (e.g. v0.15.0 or latest; default: latest)
  --install-dir <dir>   Target bin directory (default: /usr/local/bin or ~/.local/bin)
  --dry-run             Resolve target triple and download URLs without installing
  -h, --help            Print this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || { echo "error: missing value after --version" >&2; exit 1; }
      VERSION="$2"
      shift 2
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || { echo "error: missing value after --install-dir" >&2; exit 1; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option '$1'" >&2
      usage >&2
      exit 1
      ;;
  esac
done

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64)
      echo "aarch64-apple-darwin"
      ;;
    Darwin:x86_64|Darwin:amd64)
      echo "x86_64-apple-darwin"
      ;;
    Linux:x86_64|Linux:amd64)
      echo "x86_64-unknown-linux-gnu"
      ;;
    Linux:aarch64|Linux:arm64)
      echo "aarch64-unknown-linux-gnu"
      ;;
    *)
      echo "error: unsupported platform ${os}/${arch}; supported: Linux & macOS (x86_64, arm64/aarch64)" >&2
      exit 1
      ;;
  esac
}

resolve_version_tag() {
  if [ "$VERSION" = "latest" ]; then
    local latest_url
    latest_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
    basename "$latest_url"
  else
    case "$VERSION" in
      v*) echo "$VERSION" ;;
      *) echo "v${VERSION}" ;;
    esac
  fi
}

verify_sha256() {
  local file="$1"
  local sums_file="$2"
  local expected actual
  expected="$(awk -v name="$file" '$2 == name { print $1 }' "$sums_file")"
  [ -n "$expected" ] || { echo "error: checksum not found for $file" >&2; exit 1; }
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{ print $1 }')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{ print $1 }')"
  else
    echo "error: neither sha256sum nor shasum found to verify download" >&2
    exit 1
  fi
  if [ "$actual" != "$expected" ]; then
    echo "error: SHA-256 mismatch for $file (expected $expected, got $actual)" >&2
    exit 1
  fi
}

main() {
  local target tag archive sums base_url
  target="$(detect_target)"
  if [ -z "$INSTALL_DIR" ]; then
    if [ -w "/usr/local/bin" ]; then
      INSTALL_DIR="/usr/local/bin"
    else
      INSTALL_DIR="${HOME}/.local/bin"
    fi
  fi

  if [ "$DRY_RUN" -eq 1 ] && [ "$VERSION" = "latest" ]; then
    tag="latest"
  else
    tag="$(resolve_version_tag)"
  fi

  archive="tomo-${tag}-${target}.tar.gz"
  sums="tomo-${tag}-SHA256SUMS.txt"
  base_url="https://github.com/${REPO}/releases/download/${tag}"

  if [ "$DRY_RUN" -eq 1 ]; then
    echo "Target:      ${target}"
    echo "Version:     ${tag}"
    echo "Archive URL: ${base_url}/${archive}"
    echo "Sums URL:    ${base_url}/${sums}"
    echo "Install dir: ${INSTALL_DIR}"
    exit 0
  fi

  local tmpdir
  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' EXIT

  echo "Downloading ${archive} (${tag})..."
  curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}"
  curl -fsSL "${base_url}/${sums}" -o "${tmpdir}/${sums}"

  (
    cd "$tmpdir"
    verify_sha256 "$archive" "$sums"
    tar -xzf "$archive"
  )

  mkdir -p "$INSTALL_DIR"
  install -m 0755 "${tmpdir}/tomo" "${INSTALL_DIR}/tomo"
  echo "Installed tomo to ${INSTALL_DIR}/tomo"
  "${INSTALL_DIR}/tomo" --version || true
}

main "$@"
