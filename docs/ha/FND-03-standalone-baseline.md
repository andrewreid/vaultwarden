# FND-03 Standalone baseline

What a single Vaultwarden process does today, recorded so that the HA work can show that it still does. Work package
[FND-03](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-03-freeze-standalone-behavior).

| | |
|---|---|
| Pinned commit | `8c567d959512e6bd6aa7a90a06a1bba93afd5e40` (`1.38.0-8c567d95`) |
| Recorded | 2027-01-01. `main` has only gained tests and documents since (`c130e031`) |
| Result | Every existing check that was run passes, and so does the new baseline on all four databases. **No pre-existing failures were found.** |

## Running the baseline

One command per database:

```bash
tools/standalone-baseline/run.sh sqlite
tools/standalone-baseline/run.sh mariadb
tools/standalone-baseline/run.sh mysql
tools/standalone-baseline/run.sh postgresql
```

It builds the binary with `--features sqlite,mysql,postgresql`, starts the database empty, runs the fixtures in one to
two minutes and removes the database again. It needs Node.js 24 or later. The harness uses Node.js built-ins
and installs no JavaScript packages. The header of
[`run.sh`](../../tools/standalone-baseline/run.sh) lists the options.

Building needs the MariaDB and PostgreSQL client libraries. Where pkg-config doesn't find them, `MYSQLCLIENT_LIB_DIR`,
`MYSQLCLIENT_VERSION` and `PQ_LIB_DIR` tell where they are, as in `.github/workflows/build.yml`. On macOS with
Homebrew, set `PKG_CONFIG_PATH="$(brew --prefix mariadb-connector-c)/lib/pkgconfig:$(brew --prefix libpq)/lib/pkgconfig"`
and use `CARGO_PROFILE_DEV_DEBUG=0` to reduce build size.

The database service comes from the Playwright Compose manifests and fixture environment. Each run uses a fresh
container and an OS-assigned loopback port, so runs can overlap. For MariaDB, MySQL and PostgreSQL both harnesses
support `VW_CONTAINER_RUNTIME=docker|apple` and report the selected runtime once. macOS defaults to Apple
container and reports why startup cannot proceed if the CLI or running system is unavailable. Set
`VW_CONTAINER_RUNTIME=docker` explicitly to use Docker Compose on macOS. Linux CI defaults to Docker Compose.
SQLite and external-server runs need neither engine.

The port of a server isn't held until the server binds it, so another process can take it in between. The harness only
counts a server as ready once its own log says that it has launched, and starts it on another port if it found this one
taken. A restart keeps the address, and fails if something else has it by then.

- Apple needs a compatible Apple-silicon Mac with a running Apple container system. Start it with
  `container system start` if needed. The harness was exercised on macOS 27.3 with `container` 1.8.0.
- Apple allocates 2 CPUs and 2 GiB per database by default. Set `VW_CONTAINER_CPUS` or `VW_CONTAINER_MEMORY`
  to override those allocations. It reuses the default Apple network and keeps data in the per-run writable layer.
- The Apple runner reads the fixture image, database environment, health command and port override from the
  manifests. It passes the shared fixture environment and rejects unsupported variable expansion. It polls the
  health command and waits for a database response through the published loopback port. The
  [supported Compose subset](../../tools/standalone-baseline/database-service.mjs) rejects changes to service
  properties it cannot apply. Docker continues to run the service through Compose.
- Docker uses the loopback-published port and pins the Docker context for the run when `DOCKER_HOST` is
  unset. Use `DOCKER_CONTEXT=colima VW_CONTAINER_RUNTIME=docker` to select an existing local Colima daemon.

Cleanup waits for a database startup request in flight before removing the named `vw-baseline-*` container or
Compose project. HUP, INT and TERM return 129, 130 and 143, including during teardown after passing tests.
SIGKILL of the supervisor can leave its test process group running and its database in place. Stop the
test process group before cleaning up the project whose name contains the supervisor PID. Use
`container rm --force` or `docker compose down --volumes` with the same files and project arguments as the runner.

- `VW_BASELINE_BIN=<path>` tests a binary that is already built, such as a release build.
- `VW_BASELINE_URL=<url>` runs the client fixtures against a server that is already running, such as one chosen replica.
  The fixtures that start their own server are skipped. Both `http` and `https` work, and for a certificate that Node.js
  doesn't trust there is `NODE_EXTRA_CA_CERTS`. A server that stops answering fails a fixture after 15 seconds.
- `--test-update-snapshots` records what the server does now. The change to `expected/` is then part of the review: a
  compatibility refactor should have none.
- `VW_BASELINE_DEADLINE_SECONDS=<seconds>` bounds database startup and the tests after the build, 900 seconds
  by default (1 to 86400). The runner returns 124 on expiry after cleanup.

The `Standalone baseline` workflow runs all four on Linux and uses Docker for the database containers.
Run `node --test tools/standalone-baseline/checks/*.test.mjs` for CLI-free fixture and startup interrupt checks.

## What is recorded

The fixtures drive the real binary over HTTP and WebSocket and compare the complete answers with
[`tools/standalone-baseline/expected/`](../../tools/standalone-baseline/expected). **There is one set of expectations
for all databases.** An answer is its status, its `Content-Type` and `Cache-Control`, and its body. Ids, tokens and
addresses are replaced by placeholders. Ids are numbered, so that it still shows where the same one is used. A date is
only replaced when it is one of the run itself, or the one that the client chose. The order of the keys of a JSON object
doesn't count, that of a list does.

| Area | Expected behaviour | Recorded in |
|---|---|---|
| API | Registration, prelogin, login, refresh and their failures; folders; creating, editing, trashing, restoring and deleting ciphers; the conflict on an outdated copy; sync; attachments and file Sends from reservation to download; text Sends with an access limit and a password; organizations, invitations without mail, confirmation, and read-only access; the security headers | `api.*.json` |
| Configuration | The effective value of every option in a baseline run, as the admin diagnostics report it. The four that depend on the address and the database are compared in the test, masked as the diagnostics do | `configuration.json`, `standalone.test.mjs` |
| Notifications | The handshake and who may connect; the messages that each of a series of changes sends, on both devices of the account and not on another account's; an organization's edits at a member; login with device, on the account's hub and the anonymous one; the logout when all sessions are ended | `notifications.*.json` |
| Scheduling | Which jobs run by default, and with organization events on; that each job follows its own schedule, and doesn't run when that is empty; that `JOB_POLL_INTERVAL_MS=0` turns them off; that an expired Send is kept until the job runs and then purged | `jobs.json`, `standalone.test.mjs` |
| Restart | Access and refresh tokens, and the vault, outlive a restart on the same data | `standalone.test.mjs` |
| Identity | Second factors, passkeys, approvals, refresh and revocation, and what clients are told when the database fails: see [IAM-01](IAM-01-authentication-state.md) | `identity.*.json` |

The accounts are synthetic. What a client would encrypt is derived from a label: it has the form of an encrypted string,
but doesn't decrypt to anything, and there are no secrets. Real client encryption is covered by the Playwright and SDK
tests below.

That a job ran shows in the log. It is the only thing that all jobs have in common and that is visible from the outside,
so those fixtures compare one complete log message per job, and have to follow when such a message changes. The effect
of a job is only checked for the Send purge here. [JOB-01](JOB-01-schedule-inventory.md) checks them all.

### Default schedules

The job scheduler polls every 30 seconds (`JOB_POLL_INTERVAL_MS=30000`).

| Option | Default | Runs by default |
|---|---|---|
| `SEND_PURGE_SCHEDULE` | `0 5 * * * *` | yes |
| `TRASH_PURGE_SCHEDULE` | `0 5 0 * * *` | yes |
| `INCOMPLETE_2FA_SCHEDULE` | `30 * * * * *` | yes |
| `EMERGENCY_REQUEST_TIMEOUT_SCHEDULE` | `0 7 * * * *` | yes |
| `EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE` | `0 3 * * * *` | yes |
| `AUTH_REQUEST_PURGE_SCHEDULE` | `30 * * * * *` | yes |
| `DUO_CONTEXT_PURGE_SCHEDULE` | `30 * * * * *` | yes, as `_ENABLE_DUO` is on by default |
| `EVENT_CLEANUP_SCHEDULE` | `0 10 0 * * *` | only with `ORG_EVENTS_ENABLED` and `EVENTS_DAYS_RETAIN` |
| `PURGE_INCOMPLETE_SSO_AUTH` | `0 20 0 * * *` | yes, even without SSO |
| `PURGE_SENDS_OTP` | `0 22 0 * * *` | yes |

### Configuration of a baseline run

Everything is at its default except for the following. The environment of the caller isn't passed on.

| Option | Value | Why |
|---|---|---|
| `DATA_FOLDER`, `DATABASE_URL`, `DOMAIN`, `ROCKET_ADDRESS`, `ROCKET_PORT` | per run | An empty data folder and a free port on 127.0.0.1 |
| `WEB_VAULT_ENABLED` | `false` | The web vault isn't in this repository |
| `DISABLE_ADMIN_TOKEN` | `true` | To read the effective configuration |
| `LOGIN_RATELIMIT_MAX_BURST`, `UNAUTHENTICATED_RATELIMIT_MAX_BURST` | `1000` | All requests come from one address |
| `LOG_LEVEL` | `info,vaultwarden=debug` | Jobs only log that they run at this level |
| `TZ` | `UTC` | |
| `*_SCHEDULE`, `PURGE_*`, `JOB_POLL_INTERVAL_MS` | each second, 50 ms | Only in the scheduling fixtures |

CFG-01 covers the precedence of configuration sources, admin changes, malformed input and storage.

## Observed behaviour that other packages depend on

- **BUS**: every connection of the account gets each message, including the device that made the change. That device
  recognises its own by `ContextId`, which is null for Sends, settings and logouts.
- **BUS, FIL**: reserving an attachment is what notifies the other devices, not uploading it. The fixture waits for the
  messages of the reservation before it uploads, and checks that the upload sends none. Until the upload, the cipher
  lists the attachment and its download answers 404.
- **BUS**: moving a cipher to the trash is an update (type 0). Only a permanent deletion has type 2.
- **JOB**: a job acts on what is due in the database, not on missed runs. What became due while the jobs were off is
  handled by the next run.
- **JOB**: until the purge runs, an expired Send is still returned to its owner.
- **DB**: all four databases keep the microseconds of a revision date, and the date in a notification is the one in
  the answer to the edit.
- **IAM**: tokens outlive a restart only because the RSA key is in the data folder.

## Existing checks at the pinned commit

Run on macOS 27.3 (arm64) with Rust 1.100.1, as `rust-toolchain.toml` pins, with `--locked` and
`RUSTFLAGS=-Dwarnings`. These are the steps of `.github/workflows/build.yml`.

| Check | Features | Result |
|---|---|---|
| `cargo fmt --all -- --check` | | pass |
| `cargo clippy --profile ci --workspace --all-targets` | `sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | pass |
| `cargo test --profile ci` | `sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | 95 passed |
| `cargo test --profile ci` | `sqlite,mysql,postgresql` | 88 passed |
| `cargo test --profile ci` | `sqlite` | 88 passed |
| `cargo test --profile ci` | `mysql` | 60 passed |
| `cargo test --profile ci` | `postgresql` | 60 passed |

The end-to-end tests:

| Suite | Database | Result |
|---|---|---|
| Playwright | SQLite | 24 passed |
| Playwright | MariaDB 12.3.3 | 26 passed, 2 of them the setup and teardown of the database |
| Playwright | MySQL 9.7.4 | 26 passed, as above |
| Playwright | PostgreSQL 18.7 | 26 passed, as above |
| Playwright, SSO with Keycloak 26.8.2 | SQLite | 22 passed, 2 of them the setup and teardown of Keycloak |
| `tools/sdk-live-tests/run.sh --skip-sdk-build` | SQLite | 6 test vectors passed, 4 skipped as they have no master password |

The Playwright images were built from a clean clone of the pinned commit, with the release profile and
`sqlite,mysql,postgresql,unsafe_test_mode`, for linux/arm64:

```bash
cd playwright
docker compose --profile playwright --env-file test.env run Playwright test --project=sqlite --reporter=list
```

## Results of the new baseline

With a `dev` build of `sqlite,mysql,postgresql` and `CARGO_PROFILE_DEV_DEBUG=0`, on the same machine, with the databases
in docker 29.2.1 (a Colima VM).

| Database | Version | Result |
|---|---|---|
| SQLite | 3.53.2, bundled | 15 passed |
| MariaDB | 12.3.3 | 15 passed |
| MySQL | 9.7.4 | 15 passed |
| PostgreSQL | 18.7 | 15 passed |
| `VW_BASELINE_URL`, on SQLite, over `http` and over `https` | | 11 passed, 4 skipped |

### Changes that the baseline has to notice

Each of these was made on its own to the server at the pinned commit, and the whole baseline run on SQLite. Every one
failed exactly the fixtures listed, and no others.

| Change | Failing fixtures |
|---|---|
| `src/api/notifications.rs`, `send_cipher_update`: pass `None` instead of `Some(&device.uuid)` to `create_update` | "changes by one device reach every device of the account", "changes to an organization's vault reach its members" |
| `src/api/core/ciphers.rs`: move `notify_attachment_created` from the reservation (`post_attachment_v2`) to the upload (`save_attachment`) | "changes by one device reach every device of the account" |
| `src/util.rs`, `AppHeaders`: answer `/attachments/` with `Cache-Control: public, max-age=3600` | "attachments" |
| `src/api/core/sends.rs`, `post_send`: answer with the `deletionDate` `2099-01-01T00:00:00.000000Z` | "Sends" |
| `src/api/admin.rs`, `get_diagnostics_config`: answer with status 500 and the same JSON | "effective configuration" |
| `src/config.rs`: change the default of `send_purge_schedule` to `0 6 * * * *` | "effective configuration" |
| `src/main.rs`, `schedule_jobs`: swap `emergency_notification_reminder_schedule()` and `emergency_request_timeout_schedule()` | "jobs that run" |
| `src/main.rs`, `schedule_jobs`: register the `purge_sends_otp` job only when its schedule is empty | "jobs that run" |
| `src/main.rs`, `schedule_jobs`: don't return when `job_poll_interval_ms` is 0 | "JOB_POLL_INTERVAL_MS=0 turns the jobs off, and they catch up once they are on" |

## Versions

| | |
|---|---|
| Web vault | 2026.11.5, `sha256:a13b0237bd87c1bc141f4e6e13d9edd9cd228dc055fb3ffc6fd2bfaad15ebbd7` |
| Client that the baseline identifies as | `web` 2026.11.5 |
| `@bitwarden/sdk-internal` | 0.2.0-main.1397, `a5379a25c137501629e3424de76a2c560473a8e3` |
| API version reported to clients | 2026.6.0 |
| Playwright | 1.65.1, Firefox build 1572 |
| Node.js | 24.15.0 for the baseline and the SDK tests, 26.15.1 in the Playwright image |
| Database client libraries, baseline | MariaDB Connector/C 3.4.12, libpq 18.7 |
| Database client libraries, Playwright image | libmariadb3 11.8.10, libpq5 17.12 |

## Failures

- **Pre-existing:** none found.
- **New:** none.

## Not covered

- The Playwright SSO projects on MariaDB, MySQL and PostgreSQL, which weren't run.
- The feature combinations `sqlite_system`, `enable_syslog`, `oidc-accept-*` and `unstable`, which CI doesn't build
  either, and the minimum supported Rust version 1.98.1, which CI does test.
- Push notifications, mail, two-factor login, passkeys, emergency access and S3 have no fixture here. Playwright covers
  mail and two-factor login. The notification, job, file, identity and client packages are to add the depth in their areas.
- The timing of the hubs (pings every 15 seconds, closing after 30 seconds of silence) and their connection limit.
- The desktop, mobile, browser extension and command line clients.
