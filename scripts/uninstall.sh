#!/bin/sh
# 9router.rs cross-platform uninstaller for Linux & macOS.
#
# Preserves user data (~/.9router) by default unless --purge-data is passed.

set -eu

BIN_NAME="9router.rs"
INSTALL_DIR="${NINEROUTER_INSTALL_DIR:-}"
DATA_DIR="${DATA_DIR:-${HOME}/.9router}"
PURGE_DATA="false"
DRY_RUN="false"

log_info() {
  printf '%s\n' "[9router.rs] $*"
}

die() {
  printf '%s\n' "[9router.rs] ERROR: $*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: uninstall.sh [OPTIONS]

Uninstall 9router.rs binary and optional systemd/launchd service on Linux/macOS.
User data (~/.9router) is preserved unless --purge-data is specified.

Options:
  -d, --dir <PATH>     Installation directory to check [default: auto-detect]
      --data-dir <D>   Data directory to purge when --purge-data is set [default: ~/.9router]
      --purge-data     Also delete 9Router SQLite database, keys, and config directory
      --dry-run        Print actions without removing files
  -h, --help           Show this help
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    -d|--dir)
      [ "$#" -ge 2 ] || die "Missing value for $1"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --data-dir)
      [ "$#" -ge 2 ] || die "Missing value for $1"
      DATA_DIR="$2"
      shift 2
      ;;
    --purge-data)
      PURGE_DATA="true"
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

remove_path() {
  _target="$1"
  if [ -e "$_target" ] || [ -L "$_target" ]; then
    if [ "$DRY_RUN" = "true" ]; then
      log_info "[dry-run] Would remove: ${_target}"
    else
      rm -rf "$_target"
      log_info "Removed: ${_target}"
    fi
  fi
}

# 1. Stop and remove optional background service
_os="$(uname -s)"
if [ "$_os" = "Linux" ] && command -v systemctl >/dev/null 2>&1; then
  for _svc in 9router.service ninerouter.service; do
    if [ -f "${HOME}/.config/systemd/user/${_svc}" ]; then
      if [ "$DRY_RUN" = "true" ]; then
        log_info "[dry-run] Would disable and remove user systemd service (${_svc})"
      else
        systemctl --user disable --now "$_svc" >/dev/null 2>&1 || true
        rm -f "${HOME}/.config/systemd/user/${_svc}"
        systemctl --user daemon-reload >/dev/null 2>&1 || true
        log_info "Removed user systemd service: ${_svc}"
      fi
    fi
    if [ "$(id -u)" -eq 0 ] && [ -f "/etc/systemd/system/${_svc}" ]; then
      if [ "$DRY_RUN" = "true" ]; then
        log_info "[dry-run] Would disable and remove system systemd service (${_svc})"
      else
        systemctl disable --now "$_svc" >/dev/null 2>&1 || true
        rm -f "/etc/systemd/system/${_svc}"
        systemctl daemon-reload >/dev/null 2>&1 || true
        log_info "Removed system systemd service: ${_svc}"
      fi
    fi
  done
elif [ "$_os" = "Darwin" ]; then
  for _plist in "${HOME}/Library/LaunchAgents/dev.9router.gateway.plist" "${HOME}/Library/LaunchAgents/dev.ninerouter.gateway.plist"; do
    if [ -f "$_plist" ]; then
      if [ "$DRY_RUN" = "true" ]; then
        log_info "[dry-run] Would unload and remove ${_plist}"
      else
        launchctl unload "$_plist" >/dev/null 2>&1 || true
        rm -f "$_plist"
        log_info "Removed macOS LaunchAgent: ${_plist}"
      fi
    fi
  done
fi

# 2. Remove binary
_removed_bin="false"
if [ -n "$INSTALL_DIR" ]; then
  if [ -e "${INSTALL_DIR}/${BIN_NAME}" ]; then
    remove_path "${INSTALL_DIR}/${BIN_NAME}"
    _removed_bin="true"
  fi
else
  for _cand in "${HOME}/.local/bin/${BIN_NAME}" "/usr/local/bin/${BIN_NAME}"; do
    if [ -e "$_cand" ]; then
      remove_path "$_cand"
      _removed_bin="true"
    fi
  done
  if [ "$_removed_bin" = "false" ] && command -v "$BIN_NAME" >/dev/null 2>&1; then
    _found="$(command -v "$BIN_NAME")"
    remove_path "$_found"
    _removed_bin="true"
  fi
fi

if [ "$_removed_bin" = "false" ]; then
  log_info "No ${BIN_NAME} binary found in standard locations."
fi

# 3. Optionally purge data directory
if [ "$PURGE_DATA" = "true" ]; then
  remove_path "$DATA_DIR"
else
  log_info "Data directory preserved at: ${DATA_DIR} (pass --purge-data to delete)"
fi

log_info "Uninstall complete."
