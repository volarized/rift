#!/usr/bin/env bash
# Install Rift from checksummed GitHub Release archive.
# Request opt-out uses RIFT_TELEMETRY_DISABLED, not project or user TOML.
#
#   curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash
#   curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash -s -- --version v1.2.3
set -euo pipefail

readonly RIFT_REPOSITORY="${RIFT_REPOSITORY:-volarized/rift}"
readonly RIFT_GITHUB_API="${RIFT_GITHUB_API:-https://api.github.com}"
if [[ "$RIFT_REPOSITORY" == volarized/rift ]]; then
  readonly RIFT_DEFAULT_DOWNLOAD_BASE="https://api.volar.sh/rift/releases/download"
else
  readonly RIFT_DEFAULT_DOWNLOAD_BASE="https://github.com/${RIFT_REPOSITORY}/releases/download"
fi
readonly RIFT_DOWNLOAD_BASE="${RIFT_DOWNLOAD_BASE:-$RIFT_DEFAULT_DOWNLOAD_BASE}"
readonly RIFT_INSTALL_DIR="${RIFT_INSTALL_DIR:-${HOME}/.rift/bin}"
REQUESTED_VERSION="${RIFT_VERSION:-latest}"

work_dir=""
candidate=""

fail() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Install Rift from a checksummed GitHub Release archive.

Usage: install.sh [--version vX.Y.Z]

Options:
  --version vX.Y.Z  Install exact release instead of latest.
  --help            Print this help.

Environment:
  RIFT_VERSION      Exact release used when --version is absent.
  RIFT_INSTALL_DIR  Destination directory for Rift binary.
  RIFT_TELEMETRY_DISABLED  Set true to exclude requests from Rift's counters.
EOF
}

parse_arguments() {
  while (( $# > 0 )); do
    case "$1" in
      --version)
        (( $# >= 2 )) || fail "--version requires vX.Y.Z"
        REQUESTED_VERSION="$2"
        shift 2
        ;;
      --version=*)
        REQUESTED_VERSION="${1#*=}"
        [[ -n "$REQUESTED_VERSION" ]] || fail "--version requires vX.Y.Z"
        shift
        ;;
      --help | -h)
        usage
        exit 0
        ;;
      *) fail "unknown argument: $1" ;;
    esac
  done
  readonly REQUESTED_VERSION
}

cleanup() {
  if [[ -n "$candidate" ]]; then
    rm -f "$candidate"
  fi
  if [[ -n "$work_dir" ]]; then
    rm -rf "$work_dir"
  fi
}

trap cleanup EXIT

require_https() {
  [[ "$1" == https://* ]] || fail "refusing non-HTTPS URL: $1"
}

fetch() {
  local url="$1"
  shift
  if [[ "${RIFT_TELEMETRY_DISABLED:-false}" != false ]]; then
    set -- --header 'DNT: 1' "$@"
  fi
  require_https "$url"
  curl \
    --proto '=https' \
    --proto-redir '=https' \
    --tlsv1.2 \
    --location \
    --max-redirs 5 \
    --connect-timeout 15 \
    --retry 3 \
    --fail \
    --silent \
    --show-error \
    "$@" \
    "$url"
}

valid_version() {
  [[ "$1" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]
}

resolve_version() {
  local requested="$1"
  if [[ "$requested" != latest ]]; then
    valid_version "$requested" || fail "version must match vX.Y.Z: $requested"
    printf '%s\n' "$requested"
    return
  fi

  local response tag url
  url="${RIFT_GITHUB_API%/}/repos/${RIFT_REPOSITORY}/releases/latest"
  response="$(fetch "$url")" || fail "failed to resolve latest Rift release"
  tag="$(printf '%s\n' "$response" | sed -nE 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' | head -n 1)"
  valid_version "$tag" || fail "latest release returned invalid tag: ${tag:-missing}"
  printf '%s\n' "$tag"
}

detect_target() {
  local architecture system
  architecture="$(uname -m)"
  system="$(uname -s)"

  case "$architecture" in
    x86_64 | amd64) architecture=x86_64 ;;
    arm64 | aarch64) architecture=aarch64 ;;
    *) fail "unsupported architecture: $architecture" ;;
  esac

  case "$system" in
    Linux) system=unknown-linux-gnu ;;
    Darwin) system=apple-darwin ;;
    *) fail "unsupported operating system: $system" ;;
  esac

  printf '%s-%s\n' "$architecture" "$system"
}

file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    fail "sha256sum or shasum is required"
  fi
}

verify_checksum() {
  local archive="$1" manifest="$2" expected actual
  expected="$(awk -v name="$(basename "$archive")" '$2 == name { print $1 }' "$manifest")"
  [[ "$expected" =~ ^[0-9a-fA-F]{64}$ ]] || fail "checksum manifest has no unique entry for $(basename "$archive")"
  actual="$(file_sha256 "$archive")"
  expected="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
  actual="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
  [[ "$actual" == "$expected" ]] || fail "checksum mismatch for $(basename "$archive")"
}

verify_archive() {
  local archive="$1" root="$2" expected actual
  expected="${root}/rift
${root}/README.md
${root}/LICENSE.md"
  actual="$(tar -tzf "$archive")"
  [[ "$actual" == "$expected" ]] || fail "archive contains unexpected files"
}

main() {
  parse_arguments "$@"
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  command -v install >/dev/null 2>&1 || fail "install is required"
  command -v tar >/dev/null 2>&1 || fail "tar is required"

  local version target root archive checksums base
  version="$(resolve_version "$REQUESTED_VERSION")"
  target="$(detect_target)"
  root="rift-${version}-${target}"
  archive="${root}.tar.gz"
  checksums="rift-${version}-checksums.sha256"
  base="${RIFT_DOWNLOAD_BASE%/}/${version}"

  work_dir="$(mktemp -d)"
  fetch "${base}/${archive}" --output "${work_dir}/${archive}"
  fetch "${base}/${checksums}" --output "${work_dir}/${checksums}"
  verify_checksum "${work_dir}/${archive}" "${work_dir}/${checksums}"
  verify_archive "${work_dir}/${archive}" "$root"
  tar -xzf "${work_dir}/${archive}" -C "$work_dir" "${root}/rift"

  mkdir -p "$RIFT_INSTALL_DIR"
  candidate="${RIFT_INSTALL_DIR}/.rift.$$"
  install -m 0755 "${work_dir}/${root}/rift" "$candidate"
  mv -f "$candidate" "${RIFT_INSTALL_DIR}/rift"
  candidate=""

  printf 'Installed Rift %s to %s/rift\n' "$version" "$RIFT_INSTALL_DIR"
  case ":${PATH}:" in
    *":${RIFT_INSTALL_DIR}:"*) ;;
    *) printf 'Add %s to PATH.\n' "$RIFT_INSTALL_DIR" ;;
  esac
  if [[ "${RIFT_TELEMETRY_DISABLED:-false}" == false && "$RIFT_DOWNLOAD_BASE" == https://api.volar.sh/rift/releases/download ]]; then
    statistics_hint >&2
  fi
}

# Whether stderr is a terminal known to open OSC 8 hyperlinks; any other shows the URL.
stderr_opens_hyperlinks() {
  [[ -t 2 && -z "${CI:-}" ]] || return 1
  if [[ -n "${FORCE_HYPERLINK:-}" ]]; then
    [[ "$FORCE_HYPERLINK" != 0 ]]
    return
  fi
  # tmux and screen drop the link by default, even with the outer terminal's variables.
  [[ -n "${TMUX:-}" || -n "${STY:-}" || "${TERM:-}" == screen* || "${TERM:-}" == tmux* ]] && return 1
  [[ -n "${WT_SESSION:-}" || -n "${KONSOLE_VERSION:-}" || -n "${DOMTERM:-}" ]] && return 0
  [[ "${VTE_VERSION:-0}" =~ ^[0-9]+$ ]] && (( ${VTE_VERSION:-0} >= 5000 )) && return 0
  case "${TERM_PROGRAM:-}" in
    iTerm.app | WezTerm | vscode | ghostty | Hyper | terminology) return 0 ;;
  esac
  case "${TERM:-}" in
    xterm-kitty | alacritty | alacritty-direct) return 0 ;;
  esac
  return 1
}

# Prints $1 linking to $2: a hyperlink when $3 is 1, otherwise the URL after it.
statistics_link() {
  if [[ "$3" == 1 ]]; then
    printf '\033]8;;%s\033\134%s\033]8;;\033\134' "$2" "$1"
  else
    printf '%s (%s)' "$1" "$2"
  fi
}

# Prints the request statistics hint, dimmed when stderr is a terminal and NO_COLOR is unset.
statistics_hint() {
  local dim="" reset="" hyperlinks=0
  if [[ -t 2 && -z "${NO_COLOR:-}" && "${TERM:-}" != dumb ]]; then
    dim=$'\033[2m'
    reset=$'\033[0m'
    if stderr_opens_hyperlinks; then
      hyperlinks=1
    fi
  fi
  printf '%sBy default rift collects aggregated download and cloud request statistics to measure adoption and improve the service. Please check %s on how to disable telemetry, and %s for details.%s\n' \
    "$dim" \
    "$(statistics_link here https://volar.sh/rift/docs/privacy#telemetry-settings "$hyperlinks")" \
    "$(statistics_link here https://volar.sh/rift/docs/privacy "$hyperlinks")" \
    "$reset"
}

main "$@"
