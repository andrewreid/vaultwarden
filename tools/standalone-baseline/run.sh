#!/usr/bin/env bash
# Runs the standalone baseline: recorded expectations of what a vaultwarden process does, checked from the outside.
# See docs/ha/FND-03-standalone-baseline.md.
#
# Usage: tools/standalone-baseline/run.sh <sqlite|mariadb|mysql|postgresql> [<node --test args>]
#
# Arguments after the backend go to Node.js, e.g. `--test-name-pattern=Sends` to run some of the fixtures, or
# `--test-update-snapshots` to record what the server does now in expected/.
#
# The databases are those of playwright/docker-compose.yml, started empty and removed afterwards. Each run has a
# compose project of its own, named vw-baseline-*, so runs don't get in each other's way, nor in that of Playwright.
#
# Environment:
# - VW_BASELINE_BIN: the binary to test. By default it is built with the features `sqlite,mysql,postgresql`.
# - VW_BASELINE_FILE_STORAGE=s3: run only FIL-01, with a loopback object store and an S3-enabled binary.
# - VW_BASELINE_URL: test the server that runs there instead. Nothing is built or started, and the fixtures that need to
#   start the server are skipped. Its DOMAIN has to be this URL, and its rate limits raised as in lib.mjs.
# - VW_BASELINE_DEADLINE_SECONDS: how long the test run may take before it is killed and fails. By default 900.
#
# Needs: Node.js >= 24 and, for the databases, docker with the compose plugin.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
VW_DIR="$(cd "${HERE}/../.." && pwd)"

backend="${1:-}"
case "${backend}" in
  sqlite) service="" ;;
  mariadb) service=Mariadb prefix=MARIADB scheme=mysql port=3306 ;;
  mysql) service=Mysql prefix=MYSQL scheme=mysql port=3306 ;;
  postgresql) service=Postgres prefix=POSTGRES scheme=postgresql port=5432 ;;
  *) echo "Usage: $0 <sqlite|mariadb|mysql|postgresql> [<node --test args>]" >&2; exit 2 ;;
esac
shift

deadline="${VW_BASELINE_DEADLINE_SECONDS:-900}"
[[ "${deadline}" =~ ^[1-9][0-9]*$ ]] || { echo "VW_BASELINE_DEADLINE_SECONDS has to be a number of seconds" >&2; exit 2; }
# The test run's temporary folder, so that what a killed run leaves in it is removed too
scratch="$(mktemp -d "${TMPDIR:-/tmp}/vw-baseline-run-XXXXXX")"
# Cleanup that fails is reported, and changes neither the result nor what else is cleaned up
# shellcheck disable=SC2329 # invoked by the traps
remove_scratch() { rm -rf "${scratch}" || echo "Cleanup failed: could not remove ${scratch}" >&2; }
trap remove_scratch EXIT

features=sqlite,mysql,postgresql
fixtures=("${HERE}"/*.test.mjs)
if [[ "${VW_BASELINE_FILE_STORAGE:-}" == s3 ]]; then
  features+=,s3
  fixtures=("${HERE}/file-operations.test.mjs")
fi

if [[ -z "${VW_BASELINE_URL:-}" ]]; then
  if [[ -z "${VW_BASELINE_BIN:-}" ]]; then
    # A relative folder is meant from where this is called, not from where cargo runs
    target_dir="${CARGO_TARGET_DIR:-${VW_DIR}/target}"
    [[ "${target_dir}" == /* ]] || target_dir="${PWD}/${target_dir}"
    (cd "${VW_DIR}" && cargo build --locked --target-dir "${target_dir}" --features "${features}")
    export VW_BASELINE_BIN="${target_dir}/debug/vaultwarden"
  fi

  if [[ -n "${service}" ]]; then
    PLAYWRIGHT="${VW_DIR}/playwright"
    project="vw-baseline-$$-${RANDOM}"
    compose() {
      docker compose --project-name "${project}" --project-directory "${PLAYWRIGHT}" \
        --file "${PLAYWRIGHT}/docker-compose.yml" --file "${HERE}/compose.yml" --env-file "${PLAYWRIGHT}/test.env" \
        --profile playwright "$@"
    }
    setting() { sed -nE "s/^${prefix}_($1)=//p" "${PLAYWRIGHT}/test.env"; }

    trap 'compose down --volumes || echo "Cleanup failed: project ${project} may still be there" >&2; remove_scratch' EXIT
    compose up --detach --wait "${service}"
    address="$(compose port "${service}" "${port}")"
    VW_BASELINE_DATABASE_URL="${scheme}://$(setting USER):$(setting PASSWORD)@${address}/$(setting "DB|DATABASE")"
    export VW_BASELINE_DATABASE_URL
  fi
fi

# One file at a time, as they share the database. A test that hangs fails, and nothing that it leaves open holds up the end.
# The runner itself can hang too, such as on a truncated report, which only a deadline outside Node.js ends. It runs in
# a process group of its own, led by a subshell that reports how Node.js exited and then stays until the group is killed,
# so that the group's id can't be another's by then. Ctrl-C and a cancelled job only reach this script, which kills it.
signal=0
trap 'signal=129' HUP
trap 'signal=130' INT
trap 'signal=143' TERM

set -m
(
  set +e +m
  export TMPDIR="${scratch}"
  node --test --test-concurrency=1 --test-timeout=120000 --test-force-exit "$@" "${fixtures[@]}"
  echo "$?" >"${scratch}/exit-status"
  while kill -0 "$$"; do sleep 1; done
) </dev/null &
runner=$!
set +m

# A run that has finished keeps its own result, even if this script only gets to see that after the deadline
end=$((SECONDS + deadline))
status=""
while ((!signal)) && [[ ! -s "${scratch}/exit-status" ]]; do
  if ((SECONDS > end)) && [[ ! -s "${scratch}/exit-status" ]]; then
    echo "The tests did not finish within ${deadline} seconds (VW_BASELINE_DEADLINE_SECONDS) and were killed" >&2
    status=124
    break
  fi
  sleep 0.2
done
[[ -n "${status}" ]] || ((signal)) || status="$(<"${scratch}/exit-status")"
# Also when Node.js has exited, as it can leave servers behind
kill -KILL -- "-${runner}" 2>/dev/null || true
wait "${runner}" 2>/dev/null || true
((!signal)) || status="${signal}"
exit "${status}"
