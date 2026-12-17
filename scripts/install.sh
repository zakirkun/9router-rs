#!/bin/sh
# 9router.rs cross-platform installer for Linux, macOS, Raspberry Pi & WSL.
#
# Quick install:
#   curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh | sh
#
# Parameterized install:
#   curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \
#     | sh -s -- --version v0.6.3 --dir /usr/local/bin --service

set -eu

BIN_NAME="9router.rs"
DEFAULT_REPO="zakirkun/9router-rs"

REPO="${NINEROUTER_REPO:-$DEFAULT_REPO}"
VERSION="${NINEROUTER_VERSION:-latest}"
INSTALL_DIR="${NINEROUTER_INSTALL_DIR:-}"
TARGET_OVERRIDE="${NINEROUTER_TARGET:-}"
LIBC_MODE="${NINEROUTER_LIBC:-auto}"
MACOS_UNIVERSAL="false"
NO_MODIFY_PATH="false"
NO_VERIFY="false"
INSTALL_SERVICE="false"
DRY_RUN="false"
LOCAL_ARCHIVE=""
LOCAL_CHECKSUM_FILE=""
TMP_DIR=""

log_info() {
  printf '%s\n' "[9router.rs] $*"
}

log_warn() {
  printf '%s\n' "[9router.rs] WARNING: $*" >&2
}

die() {
  printf '%s\n' "[9router.rs] ERROR: $*" >&2
  exit 1
}

cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Cross-platform installer for 9router.rs (9Router Rust gateway).
Automatically detects OS, CPU architecture, macOS Rosetta 2, and Linux libc/glibc version.

Options:
  -v, --version <VER>       Version tag to install (e.g. v0.6.3 or latest) [default: latest]
  -d, --dir <PATH>          Installation directory [default: ~/.local/bin, or /usr/local/bin as root]
  -t, --target <TRIPLE>     Override Rust target triple (e.g. aarch64-unknown-linux-musl)
      --libc <MODE>         Linux libc preference: auto, gnu, musl [default: auto]
      --universal           Install macOS universal binary (arm64 + x86_64)
      --repo <OWNER/REPO>   GitHub repository [default: zakirkun/9router-rs]
      --archive <FILE>      Install from a local .tar.gz archive (offline/air-gapped)
      --checksum-file <F>   Local SHA256SUMS.txt to verify --archive against
      --service             Install and enable background service (systemd on Linux, launchd on macOS)
      --no-modify-path      Do not update shell rc files (~/.bashrc, ~/.zshrc, etc.)
      --no-verify           Skip SHA-256 checksum verification (not recommended)
      --dry-run             Resolve device/target/URL and print plan without installing
  -h, --help                Show this help

Environment variables:
  NINEROUTER_VERSION, NINEROUTER_INSTALL_DIR, NINEROUTER_TARGET,
  NINEROUTER_LIBC, NINEROUTER_REPO, GITHUB_TOKEN
EOF
}

parse_args() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -v|--version)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        VERSION="$2"
        shift 2
        ;;
      -d|--dir)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        INSTALL_DIR="$2"
        shift 2
        ;;
      -t|--target)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        TARGET_OVERRIDE="$2"
        shift 2
        ;;
      --libc)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        LIBC_MODE="$2"
        shift 2
        ;;
      --universal)
        MACOS_UNIVERSAL="true"
        shift
        ;;
      --repo)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        REPO="$2"
        shift 2
        ;;
      --archive)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        LOCAL_ARCHIVE="$2"
        shift 2
        ;;
      --checksum-file)
        [ "$#" -ge 2 ] || die "Missing value for $1"
        LOCAL_CHECKSUM_FILE="$2"
        shift 2
        ;;
      --service)
        INSTALL_SERVICE="true"
        shift
        ;;
      --no-modify-path)
        NO_MODIFY_PATH="true"
        shift
        ;;
      --no-verify)
        NO_VERIFY="true"
        shift
        ;;
      --dry-run)
        DRY_RUN="true"
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "Unknown option: $1 (run with --help)"
        ;;
    esac
  done
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1
}

http_download() {
  _url="$1"
  _dest="$2"
  if need_cmd curl; then
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      curl -fsSL --retry 3 --retry-delay 1 \
        -H "Authorization: Bearer ${GITHUB_TOKEN}" \
        -H "User-Agent: ninerouter-installer" \
        -o "$_dest" "$_url"
    else
      curl -fsSL --retry 3 --retry-delay 1 \
        -H "User-Agent: ninerouter-installer" \
        -o "$_dest" "$_url"
    fi
  elif need_cmd wget; then
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      wget -q --tries=3 \
        --header="Authorization: Bearer ${GITHUB_TOKEN}" \
        --header="User-Agent: ninerouter-installer" \
        -O "$_dest" "$_url"
    else
      wget -q --tries=3 \
        --header="User-Agent: ninerouter-installer" \
        -O "$_dest" "$_url"
    fi
  else
    die "Neither curl nor wget is installed. Please install one and retry."
  fi
}

resolve_latest_tag() {
  _tag=""
  # 1. Prefer redirect resolution on /releases/latest (avoids GitHub API rate limits)
  if need_cmd curl; then
    _eff_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
      -H "User-Agent: ninerouter-installer" \
      "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)"
    case "$_eff_url" in
      */releases/tag/*)
        _tag="${_eff_url##*/releases/tag/}"
        _tag="${_tag%%\?*}"
        ;;
    esac
  fi

  # 2. Fallback to GitHub Releases API
  if [ -z "$_tag" ]; then
    _api_tmp="${TMP_DIR}/latest.json"
    http_download "https://api.github.com/repos/${REPO}/releases/latest" "$_api_tmp" \
      || die "Failed to resolve latest release for ${REPO}. Specify --version vX.Y.Z explicitly."
    _tag="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$_api_tmp" | head -n 1)"
  fi

  [ -n "$_tag" ] || die "Could not determine latest release tag for ${REPO}."
  printf '%s' "$_tag"
}

detect_linux_libc() {
  case "$LIBC_MODE" in
    musl)
      printf '%s' "musl"
      return
      ;;
    gnu)
      printf '%s' "gnu"
      return
      ;;
    auto) ;;
    *)
      die "Invalid --libc mode: ${LIBC_MODE} (expected auto, gnu, or musl)"
      ;;
  esac

  # Check explicit musl dynamic loader presence (Alpine, Void musl, OpenWrt, etc.)
  for _loader in /lib/ld-musl-*.so* /usr/lib/ld-musl-*.so*; do
    if [ -e "$_loader" ]; then
      printf '%s' "musl"
      return
    fi
  done

  if need_cmd ldd; then
    _ldd_out="$(ldd --version 2>&1 || true)"
    if printf '%s' "$_ldd_out" | grep -qi 'musl'; then
      printf '%s' "musl"
      return
    fi
    # Check glibc >= 2.35 (matches ubuntu-22.04 build host). Older distros use static musl.
    _glibc_ver="$(printf '%s\n' "$_ldd_out" | head -n 1 | sed -n 's/.* \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p')"
    if [ -n "$_glibc_ver" ]; then
      _major="${_glibc_ver%%.*}"
      _minor="${_glibc_ver#*.}"
      if [ "$_major" -gt 2 ] || { [ "$_major" -eq 2 ] && [ "$_minor" -ge 35 ]; }; then
        printf '%s' "gnu"
        return
      fi
      log_info "Detected glibc ${_glibc_ver} (< 2.35); selecting static musl binary for compatibility"
      printf '%s' "musl"
      return
    fi
  fi

  # Safe fallback: static musl works across virtually all Linux environments
  printf '%s' "musl"
}

detect_target() {
  if [ -n "$TARGET_OVERRIDE" ]; then
    printf '%s' "$TARGET_OVERRIDE"
    return
  fi

  _os="$(uname -s)"
  _arch="$(uname -m)"

  case "$_os" in
    Linux)
      _libc="$(detect_linux_libc)"
      case "$_arch" in
        x86_64|amd64)
          printf '%s' "x86_64-unknown-linux-${_libc}"
          ;;
        aarch64|arm64)
          printf '%s' "aarch64-unknown-linux-${_libc}"
          ;;
        armv7l|armv7*|armhf)
          if [ "$_libc" = "musl" ]; then
            printf '%s' "armv7-unknown-linux-musleabihf"
          else
            printf '%s' "armv7-unknown-linux-gnueabihf"
          fi
          ;;
        *)
          die "Unsupported Linux architecture: ${_arch}. Try --target or build from source with Cargo."
          ;;
      esac
      ;;
    Darwin)
      if [ "$MACOS_UNIVERSAL" = "true" ]; then
        printf '%s' "universal-apple-darwin"
        return
      fi
      # Detect Apple Silicon running inside Rosetta 2 x86_64 shell
      if [ "$_arch" = "x86_64" ] && need_cmd sysctl; then
        if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || printf '0')" = "1" ]; then
          _arch="arm64"
        fi
      fi
      case "$_arch" in
        arm64|aarch64)
          printf '%s' "aarch64-apple-darwin"
          ;;
        x86_64|amd64)
          printf '%s' "x86_64-apple-darwin"
          ;;
        *)
          die "Unsupported macOS architecture: ${_arch}."
          ;;
      esac
      ;;
    MINGW*|MSYS*|CYGWIN*)
      die "Windows detected (${_os}). Run the PowerShell installer instead: irm https://raw.githubusercontent.com/${REPO}/main/scripts/install.ps1 | iex"
      ;;
    *)
      die "Unsupported operating system: ${_os}. Supported: Linux, macOS (and Windows via install.ps1)."
      ;;
  esac
}

compute_sha256() {
  _file="$1"
  if need_cmd sha256sum; then
    sha256sum "$_file" | awk '{print $1}'
  elif need_cmd shasum; then
    shasum -a 256 "$_file" | awk '{print $1}'
  elif need_cmd openssl; then
    openssl dgst -sha256 "$_file" | awk '{print $NF}'
  else
    die "No SHA-256 tool found (need sha256sum, shasum, or openssl). Pass --no-verify to skip."
  fi
}

verify_checksum() {
  _archive_path="$1"
  _archive_name="$2"
  _sums_file="$3"

  _expected="$(awk -v name="$_archive_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$_sums_file")"
  [ -n "$_expected" ] || die "Checksum for ${_archive_name} not found in ${_sums_file}"

  _actual="$(compute_sha256 "$_archive_path")"
  if [ "$_actual" != "$_expected" ]; then
    die "SHA-256 mismatch for ${_archive_name}! expected=${_expected} actual=${_actual}"
  fi
  log_info "SHA-256 verified (${_actual})"
}

resolve_install_dir() {
  if [ -n "$INSTALL_DIR" ]; then
    printf '%s' "$INSTALL_DIR"
    return
  fi
  if [ "$(id -u)" -eq 0 ]; then
    printf '%s' "/usr/local/bin"
  else
    printf '%s' "${HOME}/.local/bin"
  fi
}

append_path_if_missing() {
  _rc_file="$1"
  _line="$2"
  _dir="$3"
  [ -f "$_rc_file" ] || return 0
  if grep -F "$_dir" "$_rc_file" >/dev/null 2>&1; then
    return 0
  fi
  {
    printf '\n# Added by 9router.rs installer\n'
    printf '%s\n' "$_line"
  } >> "$_rc_file"
  log_info "Added ${_dir} to PATH in ${_rc_file}"
}

ensure_in_path() {
  _dir="$1"
  case ":${PATH:-}:" in
    *":${_dir}:"*)
      return 0
      ;;
  esac

  if [ "$NO_MODIFY_PATH" = "true" ]; then
    log_info "Add ${_dir} to your PATH: export PATH=\"${_dir}:\$PATH\""
    return 0
  fi

  _export_line="export PATH=\"${_dir}:\$PATH\""
  _updated="false"

  for _rc in "${HOME}/.zshrc" "${HOME}/.bashrc" "${HOME}/.profile"; do
    if [ -f "$_rc" ]; then
      append_path_if_missing "$_rc" "$_export_line" "$_dir"
      _updated="true"
    fi
  done

  _fish_cfg="${HOME}/.config/fish/config.fish"
  if [ -f "$_fish_cfg" ]; then
    append_path_if_missing "$_fish_cfg" "fish_add_path ${_dir}" "$_dir"
    _updated="true"
  fi

  if [ "$_updated" = "false" ] && [ -n "${HOME:-}" ]; then
    touch "${HOME}/.profile"
    append_path_if_missing "${HOME}/.profile" "$_export_line" "$_dir"
  fi

  log_info "Restart your shell or run: export PATH=\"${_dir}:\$PATH\""
}

install_background_service() {
  _bin_path="$1"
  _os="$(uname -s)"

  if [ "$_os" = "Linux" ]; then
    if ! need_cmd systemctl; then
      log_warn "systemctl not found; skipping systemd service setup."
      return 0
    fi
    if [ "$(id -u)" -eq 0 ]; then
      _unit="/etc/systemd/system/9router.service"
      cat > "$_unit" <<EOF
[Unit]
Description=9Router AI Routing Gateway (9router.rs)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=${_bin_path} --host 127.0.0.1 --port 20128
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
      systemctl daemon-reload
      systemctl enable --now 9router.service || log_warn "Could not auto-start systemd service"
      log_info "Installed system service: ${_unit}"
    else
      _unit_dir="${HOME}/.config/systemd/user"
      _unit="${_unit_dir}/9router.service"
      mkdir -p "$_unit_dir"
      cat > "$_unit" <<EOF
[Unit]
Description=9Router AI Routing Gateway (9router.rs)
After=network-online.target

[Service]
Type=simple
ExecStart=${_bin_path} --host 127.0.0.1 --port 20128
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
      systemctl --user daemon-reload || true
      systemctl --user enable --now 9router.service || log_warn "Run 'systemctl --user enable --now 9router.service' in a user systemd session"
      log_info "Installed user systemd service: ${_unit}"
    fi
  elif [ "$_os" = "Darwin" ]; then
    _plist_dir="${HOME}/Library/LaunchAgents"
    _plist="${_plist_dir}/dev.9router.gateway.plist"
    _log_dir="${HOME}/Library/Logs/9router"
    mkdir -p "$_plist_dir" "$_log_dir"
    cat > "$_plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.9router.gateway</string>
  <key>ProgramArguments</key>
  <array>
    <string>${_bin_path}</string>
    <string>--host</string>
    <string>127.0.0.1</string>
    <string>--port</string>
    <string>20128</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>${_log_dir}/stdout.log</string>
  <key>StandardErrorPath</key>
  <string>${_log_dir}/stderr.log</string>
</dict>
</plist>
EOF
    launchctl unload "$_plist" >/dev/null 2>&1 || true
    launchctl load -w "$_plist" || log_warn "Could not auto-load LaunchAgent; run: launchctl load -w ${_plist}"
    log_info "Installed macOS LaunchAgent: ${_plist}"
  fi
}

main() {
  parse_args "$@"
  TMP_DIR="$(mktemp -d)"

  _target="$(detect_target)"
  _dest_dir="$(resolve_install_dir)"

  if [ -n "$LOCAL_ARCHIVE" ]; then
    [ -f "$LOCAL_ARCHIVE" ] || die "Archive not found: ${LOCAL_ARCHIVE}"
    _archive_path="$LOCAL_ARCHIVE"
    _archive_name="$(basename "$LOCAL_ARCHIVE")"
    _tag="$VERSION"
    _download_url="file://${LOCAL_ARCHIVE}"
  else
    if [ "$VERSION" = "latest" ]; then
      _tag="$(resolve_latest_tag)"
    else
      case "$VERSION" in
        v*) _tag="$VERSION" ;;
        *)  _tag="v${VERSION}" ;;
      esac
    fi
    _archive_name="${BIN_NAME}-${_tag}-${_target}.tar.gz"
    _download_url="https://github.com/${REPO}/releases/download/${_tag}/${_archive_name}"
    _checksum_url="https://github.com/${REPO}/releases/download/${_tag}/SHA256SUMS.txt"
    _archive_path="${TMP_DIR}/${_archive_name}"
  fi

  log_info "Target:      ${_target}"
  log_info "Version:     ${_tag}"
  log_info "Install dir: ${_dest_dir}"
  log_info "Source:      ${_download_url}"

  if [ "$DRY_RUN" = "true" ]; then
    log_info "Dry run complete (no files written)."
    exit 0
  fi

  need_cmd tar || die "tar is required to extract the release archive."

  if [ -z "$LOCAL_ARCHIVE" ]; then
    log_info "Downloading ${_archive_name}..."
    http_download "$_download_url" "$_archive_path" \
      || die "Failed to download ${_download_url}"

    if [ "$NO_VERIFY" != "true" ]; then
      _sums_path="${TMP_DIR}/SHA256SUMS.txt"
      log_info "Downloading SHA256SUMS.txt..."
      http_download "$_checksum_url" "$_sums_path" \
        || die "Failed to download ${_checksum_url} (use --no-verify to bypass)"
      verify_checksum "$_archive_path" "$_archive_name" "$_sums_path"
    fi
  elif [ "$NO_VERIFY" != "true" ] && [ -n "$LOCAL_CHECKSUM_FILE" ]; then
    verify_checksum "$_archive_path" "$_archive_name" "$LOCAL_CHECKSUM_FILE"
  fi

  _extract_dir="${TMP_DIR}/extract"
  mkdir -p "$_extract_dir"
  tar -xzf "$_archive_path" -C "$_extract_dir"

  _extracted_bin=""
  if [ -f "${_extract_dir}/${BIN_NAME}" ]; then
    _extracted_bin="${_extract_dir}/${BIN_NAME}"
  else
    _extracted_bin="$(find "$_extract_dir" -maxdepth 3 -type f -name "$BIN_NAME" | head -n 1)"
  fi
  [ -n "$_extracted_bin" ] && [ -f "$_extracted_bin" ] || die "Binary '${BIN_NAME}' not found inside ${_archive_name}"

  mkdir -p "$_dest_dir"
  _staged_dest="${_dest_dir}/.${BIN_NAME}.tmp.$$"
  _final_bin="${_dest_dir}/${BIN_NAME}"
  cp "$_extracted_bin" "$_staged_dest"
  chmod 0755 "$_staged_dest"
  mv -f "$_staged_dest" "$_final_bin"

  if [ "$(uname -s)" = "Darwin" ] && need_cmd xattr; then
    xattr -d com.apple.quarantine "$_final_bin" >/dev/null 2>&1 || true
  fi

  log_info "Installed ${_final_bin}"
  ensure_in_path "$_dest_dir"

  if [ "$INSTALL_SERVICE" = "true" ]; then
    install_background_service "$_final_bin"
  fi

  if "$_final_bin" --version >/dev/null 2>&1; then
    log_info "Verified: $("$_final_bin" --version)"
  fi

  log_info "Done! Start the gateway with:"
  log_info "  ${BIN_NAME} --host 127.0.0.1 --port 20128"
}

main "$@"
