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
# - VW_BASELINE_TEST_BIN: the unit tests of the same build. The steps of the database bootstrap then run one by one too.
# - VW_BASELINE_FILE_STORAGE=s3: run only FIL-01, with a loopback object store and an S3-enabled binary.
# - VW_BASELINE_URL: test the server that runs there instead. Nothing is built or started, and the fixtures that need to
#   start the server are skipped. Its DOMAIN has to be this URL, and its rate limits raised as in lib.mjs.
# - VW_BASELINE_DEADLINE_SECONDS: how long the test run may take before it is killed and fails. By default 900.
# - VW_BASELINE_INNODB_STATEMENT=1: start the isolated MySQL or MariaDB server with statement-based binary logging.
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
# The length is bounded too, as bash arithmetic overflows
if ! [[ "${deadline}" =~ ^[1-9][0-9]{0,4}$ ]] || ((deadline > 86400)); then
  echo "VW_BASELINE_DEADLINE_SECONDS has to be a number of seconds from 1 to 86400" >&2
  exit 2
fi
# The test run's temporary folder, so that what a killed run leaves in it is removed too
scratch="$(mktemp -d "${TMPDIR:-/tmp}/vw-baseline-run-XXXXXX")"

# Everything that is cleaned up, on every way out of this script. First the process group of the tests, if they were
# started, as it uses the rest. Cleanup that fails is reported, and changes neither the result nor what else is cleaned up.
runner="" project="" completed=""
# shellcheck disable=SC2329 # invoked by the trap
cleanup() {
  local status=$?
  set +e
  # Bash 3.2 has 0 here when `set -u` aborts the script, which must not pass for success
  ((status)) || [[ -n "${completed}" ]] || status=1
  # A second Ctrl-C or cancellation doesn't stop the cleanup
  trap '' HUP INT TERM
  if [[ -n "${runner}" ]]; then
    kill -KILL -- "-${runner}" 2>/dev/null
    wait "${runner}" 2>/dev/null
  fi
  if [[ -n "${project}" ]]; then
    compose down --volumes || echo "Cleanup failed: project ${project} may still be there" >&2
  fi
  rm -rf "${scratch}" || echo "Cleanup failed: could not remove ${scratch}" >&2
  exit "${status}"
}
trap cleanup EXIT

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
    # Others can switch the current docker context while this runs, and `down` would then miss what `up` started
    if [[ -z "${DOCKER_HOST:-}" ]]; then
      DOCKER_CONTEXT="${DOCKER_CONTEXT:-$(docker context show)}"
      export DOCKER_CONTEXT
    fi
    project="vw-baseline-$$-${RANDOM}"
    compose_files=(--file "${PLAYWRIGHT}/docker-compose.yml" --file "${HERE}/compose.yml")
    if [[ "${VW_BASELINE_INNODB_STATEMENT:-}" == 1 && "${scheme}" == mysql ]]; then
      statement_file="${scratch}/statement-binlog.yml"
      cat > "${statement_file}" <<EOF
services:
  ${service}:
    command: ["--log-bin", "--binlog-format=STATEMENT"]
EOF
      compose_files+=(--file "${statement_file}")
    fi
    compose() {
      docker compose --project-name "${project}" --project-directory "${PLAYWRIGHT}" \
        "${compose_files[@]}" --env-file "${PLAYWRIGHT}/test.env" \
        --profile playwright "$@"
    }
    setting() { sed -nE "s/^${prefix}_($1)=//p" "${PLAYWRIGHT}/test.env"; }

    compose up --detach --wait "${service}"
    address="$(compose port "${service}" "${port}")"
    VW_BASELINE_DATABASE_URL="${scheme}://$(setting USER):$(setting PASSWORD)@${address}/$(setting "DB|DATABASE")"
    export VW_BASELINE_DATABASE_URL

    # For the fixtures that change a row directly, see database.mjs
    VW_BASELINE_SQL_CLIENT="docker exec --interactive $(compose ps --quiet "${service}")"
    if [[ "${backend}" == postgresql ]]; then
      VW_BASELINE_SQL_CLIENT+=" psql --username=$(setting USER) --dbname=$(setting DB) --quiet --no-align --tuples-only --set=ON_ERROR_STOP=1"
    else
      VW_BASELINE_SQL_CLIENT+=" ${backend} --user=$(setting USER) --password=$(setting PASSWORD) --batch --skip-column-names $(setting DATABASE)"
    fi
    export VW_BASELINE_SQL_CLIENT
    # The same as a user that can create databases, which that of PostgreSQL is already. See bootstrap.test.mjs.
    VW_BASELINE_SQL_ADMIN="${VW_BASELINE_SQL_CLIENT/"--user=$(setting USER) --password=$(setting PASSWORD)"/--user=root --password=$(setting ROOT_PASSWORD)}"
    export VW_BASELINE_SQL_ADMIN
  fi
fi

# One file at a time, as they share the database. A test that hangs fails, and nothing that it leaves open holds up the end.
# The runner itself can hang too, such as on a truncated report, which only a deadline outside Node.js ends. It runs in
# a process group of its own, so that it can be killed with everything it started, also once Node.js has exited. The
# group has one more process, which waits to be killed with it, so that the group's id can't be another's by then.
# Ctrl-C and a cancelled job only reach this script: it notes them, and cleans up.
signal=0
trap 'signal=129' HUP
trap 'signal=130' INT
trap 'signal=143' TERM

set -m
(
  set +m
  export TMPDIR="${scratch}"
  while kill -0 "$$"; do sleep 1; done >/dev/null 2>&1 &
  exec node --test --test-concurrency=1 --test-timeout=120000 --test-force-exit "$@" "${fixtures[@]}"
) </dev/null &
runner=$!
set +m

end=$((SECONDS + deadline))
while ((!signal)) && kill -0 "${runner}" 2>/dev/null; do
  # A run that has finished keeps its own result, even if this script only gets to see that after the deadline
  if ((SECONDS > end)) && kill -0 "${runner}" 2>/dev/null; then
    echo "The tests did not finish within ${deadline} seconds (VW_BASELINE_DEADLINE_SECONDS) and were killed" >&2
    exit 124
  fi
  # A signal to this script's process group ends the sleep too
  sleep 0.2 || true
done
status=0
((signal)) || wait "${runner}" || status=$?
((!signal)) || status="${signal}"
completed=1
exit "${status}"
