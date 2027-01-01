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
# database container or Compose project named vw-baseline-*, separate from Playwright.
#
# Environment:
# - VW_BASELINE_BIN: the binary to test. By default it is built with the features `sqlite,mysql,postgresql`.
# - VW_BASELINE_TEST_BIN: the unit tests of the same build. The steps of the database bootstrap then run one by one too.
# - VW_BASELINE_TEST_BIN: the unit tests of the same build. The steps of the database bootstrap then run one by one too.
# - VW_BASELINE_FILE_STORAGE=s3: run only FIL-01, with a loopback object store and an S3-enabled binary.
# - VW_BASELINE_URL: test the server that runs there instead. Nothing is built or started, and the fixtures that need to
#   start the server are skipped. Its DOMAIN has to be this URL, and its rate limits raised as in lib.mjs.
# - VW_CONTAINER_RUNTIME=docker|apple: choose Docker Compose or Apple container for the database.
# - VW_BASELINE_DEADLINE_SECONDS: how long the test run may take before it is killed and fails. By default 900.
#
# Needs: Node.js >= 24 and, for the databases, Docker Compose or Apple container.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
exec node "${HERE}/baseline.mjs" "$@"
