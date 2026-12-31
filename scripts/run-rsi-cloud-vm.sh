#!/usr/bin/env bash
set -euo pipefail
set +x

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
DRIVER="${REPO_ROOT}/bench/rsi/cloud_vm_driver.py"

if [[ ! -f "${DRIVER}" ]]; then
  echo "error: driver not found at ${DRIVER}" >&2
  exit 2
fi

PYTHON_BIN="${PYTHON_BIN:-python3}"

# Defaults can be overridden via environment or explicit CLI flags.
ARGS=()
if [[ "${DRY_RUN:-false}" == "true" || "${DRY_RUN:-0}" == "1" ]]; then
  ARGS+=("--dry-run")
fi

# Pass all CLI arguments through cleanly (never echoing secret env vars).
exec "${PYTHON_BIN}" "${DRIVER}" "${ARGS[@]}" "$@"
