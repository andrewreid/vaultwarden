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
trap 'rm -rf "${scratch}"' EXIT

if [[ -z "${VW_BASELINE_URL:-}" ]]; then
  if [[ -z "${VW_BASELINE_BIN:-}" ]]; then
    # A relative folder is meant from where this is called, not from where cargo runs
    target_dir="${CARGO_TARGET_DIR:-${VW_DIR}/target}"
    [[ "${target_dir}" == /* ]] || target_dir="${PWD}/${target_dir}"
    (cd "${VW_DIR}" && cargo build --locked --target-dir "${target_dir}" --features sqlite,mysql,postgresql)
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

    trap 'rm -rf "${scratch}"; compose down --volumes' EXIT
    compose up --detach --wait "${service}"
    address="$(compose port "${service}" "${port}")"
    VW_BASELINE_DATABASE_URL="${scheme}://$(setting USER):$(setting PASSWORD)@${address}/$(setting "DB|DATABASE")"
    export VW_BASELINE_DATABASE_URL
  fi
fi

# One file at a time, as they share the database. A test that hangs fails, and nothing that it leaves open holds up the end.
# The runner itself can hang too, such as on a truncated report, which only a deadline outside Node.js ends. With job
# control each of the two has a process group of its own, so that it can be killed with everything it started.
set -m
TMPDIR="${scratch}" node --test --test-concurrency=1 --test-timeout=120000 --test-force-exit "$@" "${HERE}"/*.test.mjs \
  </dev/null &
runner=$!
(sleep "${deadline}" && touch "${scratch}/expired" && kill -KILL -- "-${runner}") >/dev/null 2>&1 &
watchdog=$!
set +m
# Ctrl-C and a cancelled job only reach this script, not the other process groups
trap 'kill -KILL -- "-${runner}" "-${watchdog}" 2>/dev/null; exit 130' HUP INT TERM

status=0
wait "${runner}" || status=$?
kill -KILL -- "-${watchdog}" 2>/dev/null || true
if [[ -e "${scratch}/expired" ]]; then
  echo "The tests did not finish within ${deadline} seconds (VW_BASELINE_DEADLINE_SECONDS) and were killed" >&2
  status=124
fi
exit "${status}"
