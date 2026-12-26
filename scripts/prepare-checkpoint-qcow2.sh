#!/usr/bin/env bash
# Prepare a VM's raw disk or UEFI pflash NVRAM image for QEMU Tier 1
# checkpoints (`snapshot-save` / `snapshot-load`) by wrapping a raw disk in a
# qcow2 overlay or converting a writable raw pflash NVRAM image to qcow2.
#
# Safety defaults:
#   - Dry-run by default: pass `--apply` to create or convert files.
#   - Refuses to touch any file currently open by a running process/VM (fails
#     closed if no process-inspection tool is available unless --force-no-lsof),
#     and refuses if `--qmp <sock>` points to a live QEMU QMP socket.
#   - Never overwrites an existing file or dangling symlink at the destination.
#   - Uses atomic temp-file creation (`0600`) + `mv -n` rename with `trap` cleanup.

set -euo pipefail

MODE=""
SRC=""
DST=""
QMP_SOCK=""
APPLY=0
FORCE_NO_LSOF=0
TMP_OUT=""

usage() {
  cat <<'EOF'
Usage:
  prepare-checkpoint-qcow2.sh --wrap-raw <raw-disk> <overlay.qcow2> [--qmp <qmp.sock>] [--force-no-lsof] [--apply]
  prepare-checkpoint-qcow2.sh --convert-pflash <vars.raw> <vars.qcow2> [--qmp <qmp.sock>] [--force-no-lsof] [--apply]

Modes:
  --wrap-raw <src> <dst>        Create a qcow2 overlay backed by <src> (raw),
                                leaving <src> untouched (read-only backing file).
  --convert-pflash <src> <dst>  Convert a writable UEFI pflash NVRAM raw image
                                (e.g. OVMF_VARS.fd) into qcow2 so QEMU can
                                snapshot disk + NVRAM atomically.

Options:
  --qmp <path>                  Refuse to run if this QMP Unix socket accepts a
                                connection (extra guard against running VMs).
  --force-no-lsof               Allow proceeding when neither fuser, lsof, nor
                                /proc is available to verify SRC is not open.
  --apply                       Actually execute qemu-img (default: dry-run).
  -h, --help                    Show this help message.
EOF
}

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

cleanup_tmp() {
  if [[ -n "$TMP_OUT" && -e "$TMP_OUT" ]]; then
    rm -f -- "$TMP_OUT" >/dev/null 2>&1 || true
  fi
}
trap cleanup_tmp EXIT

# Prefix relative paths starting with `-` with `./` so no downstream tool
# (qemu-img, dirname, basename, fuser, lsof, mv, rm, chmod) can misparse them
# as flags (T2-02).
safe_path() {
  local p="$1"
  if [[ "$p" == -* ]]; then
    printf './%s' "$p"
  else
    printf '%s' "$p"
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --wrap-raw)
      [[ -z "$MODE" ]] || die "specify only one of --wrap-raw or --convert-pflash"
      [[ $# -ge 3 ]] || die "--wrap-raw requires <raw-disk> <overlay.qcow2>"
      MODE="wrap-raw"
      SRC="$(safe_path "$2")"
      DST="$(safe_path "$3")"
      shift 3
      ;;
    --convert-pflash)
      [[ -z "$MODE" ]] || die "specify only one of --wrap-raw or --convert-pflash"
      [[ $# -ge 3 ]] || die "--convert-pflash requires <vars.raw> <vars.qcow2>"
      MODE="convert-pflash"
      SRC="$(safe_path "$2")"
      DST="$(safe_path "$3")"
      shift 3
      ;;
    --qmp)
      [[ $# -ge 2 ]] || die "--qmp requires <path>"
      QMP_SOCK="$(safe_path "$2")"
      shift 2
      ;;
    --force-no-lsof)
      FORCE_NO_LSOF=1
      shift
      ;;
    --apply)
      APPLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1 (use --help)"
      ;;
  esac
done

[[ -n "$MODE" ]] || { usage >&2; exit 2; }
[[ -f "$SRC" ]] || die "source file does not exist or is not a regular file: $SRC"
[[ ! -L "$SRC" ]] || die "source path must not be a symlink: $SRC"
# Guard both existing files AND dangling symlinks at destination (T2-03).
[[ ! -e "$DST" && ! -L "$DST" ]] || die "destination already exists or is a symlink (refusing to overwrite): $DST"

DST_DIR="$(dirname -- "$DST")"
[[ -d "$DST_DIR" && ! -L "$DST_DIR" ]] || die "destination parent directory must be a real existing directory: $DST_DIR"

command -v qemu-img >/dev/null 2>&1 || die "qemu-img not found in PATH"

# Guard 1: Refuse if an active QMP socket is reachable.
if [[ -n "$QMP_SOCK" && -S "$QMP_SOCK" ]]; then
  if command -v python3 >/dev/null 2>&1; then
    if python3 - "$QMP_SOCK" <<'PY' >/dev/null 2>&1
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(1.0)
s.connect(sys.argv[1])
s.close()
PY
    then
      die "QMP socket is live ($QMP_SOCK) — stop the VM before preparing qcow2 images"
    fi
  else
    die "QMP socket exists ($QMP_SOCK) and python3 is unavailable to verify it is stopped"
  fi
fi

# Guard 2: Refuse if any running process holds SRC open (fail-closed unless --force-no-lsof, T2-11).
check_in_use() {
  local target="$1"
  if command -v fuser >/dev/null 2>&1; then
    if fuser -- "$target" >/dev/null 2>&1; then
      die "source image is currently open by a running process/VM: $target"
    fi
  elif command -v lsof >/dev/null 2>&1; then
    if lsof -- "$target" >/dev/null 2>&1; then
      die "source image is currently open by a running process/VM: $target"
    fi
  elif [[ -d /proc ]]; then
    local real_target=""
    real_target="$(readlink -f -- "$target" 2>/dev/null || printf '%s' "$target")"
    local fd_link=""
    for fd_link in /proc/[0-9]*/fd/*; do
      [[ -L "$fd_link" ]] || continue
      if [[ "$(readlink -f -- "$fd_link" 2>/dev/null || true)" == "$real_target" ]]; then
        die "source image is currently open by a running process/VM: $target"
      fi
    done
  elif [[ "$FORCE_NO_LSOF" -eq 0 ]]; then
    die "cannot verify source image is not open (fuser/lsof/proc unavailable); pass --force-no-lsof to override"
  fi
}

check_in_use "$SRC"

# Guard 3: Verify source format using real JSON parsing (python3 or jq, T2-04).
parse_qcow_format() {
  local json_input="$1"
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import json, sys; print(json.load(sys.stdin).get("format", ""))' <<<"$json_input" 2>/dev/null || true
  elif command -v jq >/dev/null 2>&1; then
    jq -r '.format // ""' <<<"$json_input" 2>/dev/null || true
  else
    die "neither python3 nor jq is available to parse qemu-img JSON output safely"
  fi
}

INFO_JSON="$(qemu-img info --output=json -- "$SRC" 2>/dev/null || true)"
[[ -n "$INFO_JSON" ]] || die "failed to inspect source image with qemu-img info (is a VM holding a file lock on $SRC?)"
SRC_FMT="$(parse_qcow_format "$INFO_JSON")"
if [[ -z "$SRC_FMT" ]]; then
  die "failed to parse image format from qemu-img info JSON for: $SRC"
fi
if [[ "$SRC_FMT" != "raw" ]]; then
  die "expected raw source image, found format '$SRC_FMT': $SRC"
fi

SRC_ABS="$(cd -- "$(dirname -- "$SRC")" && pwd)/$(basename -- "$SRC")"

if [[ "$MODE" == "wrap-raw" ]]; then
  QEMU_HINT="-blockdev driver=file,node-name=f0,filename=$DST -blockdev driver=qcow2,node-name=q0,file=f0"
else
  QEMU_HINT="-drive if=pflash,format=qcow2,unit=1,file=$DST"
fi

if [[ "$APPLY" -eq 0 ]]; then
  printf '[DRY-RUN] Verified stopped VM & raw source (%s).\n' "$SRC_ABS"
  if [[ "$MODE" == "wrap-raw" ]]; then
    printf '[DRY-RUN] Would run (atomically via temp file + mv -n):\n  qemu-img create -f qcow2 -b %q -F raw -- %q\n' "$SRC_ABS" "$DST"
  else
    printf '[DRY-RUN] Would run (atomically via temp file + mv -n):\n  qemu-img convert -f raw -O qcow2 -- %q %q\n' "$SRC_ABS" "$DST"
  fi
  printf '[DRY-RUN] Re-run with --apply to execute.\n'
  printf '[DRY-RUN] Example QEMU flag after migration:\n  %s\n' "$QEMU_HINT"
  exit 0
fi

# Atomic write via mktemp in destination directory (0600) + mv -n (T2-03).
TMP_OUT="$(mktemp "${DST_DIR}/.prepare-qcow2.XXXXXX")"
chmod 0600 -- "$TMP_OUT"

if [[ "$MODE" == "wrap-raw" ]]; then
  CMD=(qemu-img create -f qcow2 -b "$SRC_ABS" -F raw -- "$TMP_OUT")
else
  CMD=(qemu-img convert -f raw -O qcow2 -- "$SRC_ABS" "$TMP_OUT")
fi

printf 'Running: '
printf '%q ' "${CMD[@]}"
printf '\n'
"${CMD[@]}"
chmod 0600 -- "$TMP_OUT"

# Re-check destination before atomic rename and use mv -n to avoid clobbering.
[[ ! -e "$DST" && ! -L "$DST" ]] || die "destination appeared concurrently (refusing to overwrite): $DST"
mv -n -- "$TMP_OUT" "$DST"
[[ ! -e "$TMP_OUT" && -f "$DST" && ! -L "$DST" ]] || die "atomic rename to $DST failed (destination already existed?)"
TMP_OUT=""

printf '\nVerified output image:\n'
qemu-img info -- "$DST"
printf '\nExample QEMU flag:\n  %s\n' "$QEMU_HINT"
