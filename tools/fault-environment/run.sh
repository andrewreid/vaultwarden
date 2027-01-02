#!/usr/bin/env bash
# Run isolated two-replica fault scenarios. See docs/ha/FND-04-fault-environment.md.
#
# Usage: tools/fault-environment/run.sh [<suite>]
# The suite is `scenarios` (FND-04, the default), `shared-storage` (docs/ha/FIL-02-shared-storage.md), `file-recovery`
# (docs/ha/FIL-03-upload-delete-recovery.md), `auth-state` (docs/ha/IAM-03-authentication-state-store.md), `compound`
# (docs/ha/DB-06-compound-mutations.md), or `iam06` (docs/ha/IAM-06-offline-access.md).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "${here}/../.." && pwd)"
suite="${1:-scenarios}"

if [[ ! "${suite}" =~ ^(scenarios|shared-storage|file-recovery|auth-state|compound|iam06)$ ]]; then
  echo "Usage: $0 [scenarios|shared-storage|file-recovery|auth-state|compound|iam06]" >&2
  exit 2
fi

if [[ -n "${VW_BASELINE_URL:-}" ]]; then
  echo "Unset VW_BASELINE_URL to let the lab start its own replicas." >&2
  exit 2
fi

if [[ -z "${VW_BASELINE_BIN:-}" ]]; then
  if [[ "${suite}" == "iam06" ]]; then
    export CARGO_PROFILE_DEV_DEBUG=0
  fi
  target_dir="${CARGO_TARGET_DIR:-${root}/target}"
  [[ "${target_dir}" == /* ]] || target_dir="${PWD}/${target_dir}"
  storage="${VW_FAULT_STORAGE:-local}"
  case "${storage}" in
    local) features=postgresql ;;
    s3) features=postgresql,s3 ;;
    *) echo "VW_FAULT_STORAGE must be local or s3." >&2; exit 2 ;;
  esac
  # Concurrent builds must not replace the binary used by the baseline or the other storage mode.
  target_dir="${target_dir}/fault-environment/${storage}"
  (cd "${root}" && cargo build --locked --target-dir "${target_dir}" --features "${features}")
  export VW_BASELINE_BIN="${target_dir}/debug/vaultwarden"
fi

if [[ "${suite}" == "iam06" ]]; then
  exec "${here}/iam06.sh"
fi

exec node "${here}/${suite}.mjs"
