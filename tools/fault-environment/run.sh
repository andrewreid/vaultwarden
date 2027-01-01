#!/usr/bin/env bash
# Run isolated two-replica fault scenarios. See docs/ha/FND-04-fault-environment.md.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "${here}/../.." && pwd)"

if [[ "$(uname -s)" != Linux ]]; then
  echo "Run in Linux (a Linux VM with Docker also works). Push TLS trust is scoped to the server processes via SSL_CERT_FILE." >&2
  exit 2
fi
if [[ -n "${VW_BASELINE_URL:-}" ]]; then
  echo "Unset VW_BASELINE_URL to let the lab start its own replicas." >&2
  exit 2
fi

if [[ -z "${VW_BASELINE_BIN:-}" ]]; then
  target_dir="${CARGO_TARGET_DIR:-${root}/target}"
  [[ "${target_dir}" == /* ]] || target_dir="${PWD}/${target_dir}"
  features=postgresql
  [[ "${VW_FAULT_STORAGE:-local}" != s3 ]] || features+=,s3
  (cd "${root}" && cargo build --locked --target-dir "${target_dir}" --features "${features}")
  export VW_BASELINE_BIN="${target_dir}/debug/vaultwarden"
fi

exec node "${here}/scenarios.mjs"
