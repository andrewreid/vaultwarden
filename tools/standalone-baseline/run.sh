#!/usr/bin/env bash
# Runs the standalone baseline: recorded expectations of what a vaultwarden process does, checked from the outside.
# See docs/ha/FND-03-standalone-baseline.md.
#
# Usage: tools/standalone-baseline/run.sh <sqlite|mariadb|mysql|postgresql> [<node --test args>]
#
# Arguments after the backend go to Node.js, e.g. `--test-name-pattern=Sends` to run some of the fixtures, or
# `--test-update-snapshots` to record what the server does now in expected/.
#
# The databases are those of playwright/docker-compose.yml, started empty and removed afterwards. They are the same
# containers that the Playwright tests use, so don't run both at once.
#
# Environment:
# - VW_BASELINE_BIN: the binary to test. By default it is built with the features `sqlite,mysql,postgresql`.
# - VW_BASELINE_URL: test the server that runs there instead. Nothing is built or started, and the fixtures that need to
#   start the server are skipped. Its DOMAIN has to be this URL, and its rate limits raised as in lib.mjs.
#
# Needs: Node.js >= 24 and, for the databases, docker with the compose plugin.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
VW_DIR="$(cd "${HERE}/../.." && pwd)"

backend="${1:-}"
case "${backend}" in
  sqlite) service="" ;;
  mariadb) service=Mariadb prefix=MARIADB scheme=mysql ;;
  mysql) service=Mysql prefix=MYSQL scheme=mysql ;;
  postgresql) service=Postgres prefix=POSTGRES scheme=postgresql ;;
  *) echo "Usage: $0 <sqlite|mariadb|mysql|postgresql> [<node --test args>]" >&2; exit 2 ;;
esac
shift

if [[ -z "${VW_BASELINE_URL:-}" ]]; then
  if [[ -z "${VW_BASELINE_BIN:-}" ]]; then
    (cd "${VW_DIR}" && cargo build --locked --features sqlite,mysql,postgresql)
    export VW_BASELINE_BIN="${CARGO_TARGET_DIR:-${VW_DIR}/target}/debug/vaultwarden"
  fi

  if [[ -n "${service}" ]]; then
    PLAYWRIGHT="${VW_DIR}/playwright"
    compose() {
      docker compose --project-directory "${PLAYWRIGHT}" --env-file "${PLAYWRIGHT}/test.env" \
        --profile playwright "$@"
    }
    setting() { sed -nE "s/^${prefix}_($1)=//p" "${PLAYWRIGHT}/test.env"; }

    trap 'compose rm --stop --force --volumes "${service}"' EXIT
    compose up --detach --wait --force-recreate --renew-anon-volumes "${service}"
    VW_BASELINE_DATABASE_URL="${scheme}://$(setting USER):$(setting PASSWORD)@127.0.0.1:$(setting PORT)/$(setting "DB|DATABASE")"
    export VW_BASELINE_DATABASE_URL
  fi
fi

# One file at a time, as they share the database
node --test --test-concurrency=1 "$@" "${HERE}"/*.test.mjs
