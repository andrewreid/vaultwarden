# REL-00 · Standalone compatibility evidence

[Release gate](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates#rel-00-standalone-compatibility-gate) · [FND-03 baseline](FND-03-standalone-baseline.md) · [Provider rules](FND-05-provider-rules.md#contract-fixtures-and-rel-00) · [Evidence conventions](OBS-01-measurements-and-evidence.md)

## Decision and scope

**Gate not met.** The original 15 FND-03 cases pass on both revisions on all four databases, and the candidate functional matrices and schema/rollback probes pass. The intentional changes below require separate owner review. An unconditional decision remains blocked by missing owner approval and measurements for the proposed FND-02 P0 objectives (latency, startup and N1/N5 local delivery), the baseline BUS-02 disabled-WebSocket push result, owner acceptance of intentional changes and the libpq build-environment deviation. The REL-00 gate text/backlog row itself does not specify performance: that applicability comes from FND-02 (P0 → REL-00) and OBS-01. FND-03's SQLite version is a recording error, not a qualification gap. Linux CI already supplies both candidate push fixtures and test-equivalent baseline BUS-01 evidence, as qualified below. This document supplies evidence; it does not waive those gaps or approve release.

This is qualification of one standalone process, existing JSON configuration, the local notification bus and local scheduler, and the existing SQL authentication state. PostgreSQL here is an ordinary application database, without a PostgreSQL coordination provider. No HA, managed-release, multi-site, native-client or performance support claim follows from these functional tests.

## Identity and reproducibility

| Item | Recorded value |
| --- | --- |
| Baseline application | `8c567d959512e6bd6aa7a90a06a1bba93afd5e40`, also FND-03's pinned application commit |
| Baseline confirmation | `git merge-base origin/main upstream/main` returned that same commit after fetching both `main` branches |
| Candidate | `a1d2bbb27308d4d0502031a9fe65112f7c7d123a`, `origin/main` at the beginning of this qualification; subsequent remote changes are excluded |
| FND-03 fixtures first introduced | `42fab506d9ca7d6d5baff85678b47ab69cc5f7ad`; this is a fixture/document commit, not a different application baseline |
| Harness and expectations used | Candidate commit, identical files for both binaries; no expectation updates or product changes |
| Wiki | Clone of `andrewreid/vaultwarden.wiki`, commit `546a9e2ca269231574d2c1893cc534f53d366050`; `HA-Release-Gates`, `HA-Campaign-Plan`, `High-Availability-Architecture` and `HA-Backlog.csv` |
| Evidence ID / review | REL-00-2027-01-02; operator/reviewer sign-off not recorded; owner review pending |
| Host | macOS 27.3 (26C62), arm64; a shared development host with concurrent unrelated work |
| Compiler and runner | Rust 1.100.1; Node.js 24.15.0; native Apple `container` |
| Primary build | `cargo build --locked --features sqlite,mysql,postgresql`; dev profile, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_BUILD_JOBS=2`, `CARGO_INCREMENTAL=0` |
| Optional storage build | Same command with `--features sqlite,mysql,postgresql,s3`; both applications also built without S3 |
| Native client libraries | MariaDB Connector/C 3.4.12; **libpq 19.0**, differing from FND-03's recorded 18.7 |
| Database images | MariaDB 12.3.3, MySQL 9.7.4, PostgreSQL 18.7, as pinned by the existing Playwright manifest; bundled SQLite 3.54.1 (vendor source, `libsqlite3-sys` 0.40.0), versus 3.53.2 recorded in FND-03 |
| Isolation | Disposable data directories and databases, OS-assigned IPv4 loopback ports, synthetic accounts and files. Each database container used 2 CPU / 2 GiB. Builds and database matrices ran sequentially |
| Client protocol | The built-in HTTP/WebSocket fixtures identify as web 2026.11.5. No installed client or real profile was used; `iam06` was not run |
| Clock | UTC host wall-clock timestamps in the retained run ledger; elapsed times are monotonic runner observations. No independently measured clock offset or distributed-cutoff claim |

All prerequisites are ancestors of the candidate: CFG-02 `29627905`, BUS-02 `1029f431`, JOB-02 `de35828e`, IAM-03 `a1d2bbb2`, AVL-02 `9deded2d`, DB-02 `7e36d8ae`, FIL-01 `35b49b10`. DB-03 #29, DB-04 #17 and the IAM-04 follow-up #39 were not incorporated. Candidate documentation describing planned CFG-05 integration is not evidence that the integration has shipped.

Build setup on this host:

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
export PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib
export PKG_CONFIG_PATH=/opt/homebrew/opt/mariadb-connector-c/lib/pkgconfig:/opt/homebrew/opt/libpq/lib/pkgconfig
```

The first baseline build could not locate MariaDB Connector/C; it was rerun successfully with the path above. Both revisions used their own locked dependencies and one dedicated target directory, sequentially. Their executables were copied aside before building the next revision or feature variant.

[Provenance](evidence/REL-00/provenance.json) records the four executable SHA-256 hashes, source/feature combinations and cached image index digests. The native executables are not committed.

## Standalone matrices

For each application, with `VW_BASELINE_BIN` selecting its executable:

```sh
VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh sqlite --test-reporter=tap
VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh mariadb --test-reporter=tap
VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh mysql --test-reporter=tap
VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh postgresql --test-reporter=tap
VW_BASELINE_FILE_STORAGE=s3 tools/standalone-baseline/run.sh sqlite --test-reporter=tap
```

SQLite also set `VW_BASELINE_BUS_SLOW=1` and `VW_NET01_SLOW=1`, following the pinned CI matrix. Server-backed runs did not set those opt-ins. The head runs supplied `VW_BASELINE_TEST_BIN` from the matching no-S3 unit-test build. No baseline test executable was supplied: the upstream baseline does not contain the new bootstrap/provider/state-store unit entry points. Their skips are unavailable comparisons, not equality.

| Database / storage | Baseline pass / fail / skip | Candidate pass / fail / skip |
| --- | ---: | ---: |
| sqlite / filesystem | 93 / 10 / 18 | 105 / 0 / 18 |
| postgresql / filesystem | 122 / 37 / 19 | 171 / 0 / 16 |
| mysql / filesystem | 88 / 8 / 25 | 100 / 0 / 23 |
| mariadb / filesystem | 88 / 8 / 25 | 100 / 0 / 23 |
| sqlite / loopback S3 | 7 / 0 / 0 | 7 / 0 / 0 |
| postgresql / loopback S3 | 5 / 0 / 2 | 5 / 0 / 2 |
| mysql / loopback S3 | 5 / 0 / 2 | 5 / 0 / 2 |
| mariadb / loopback S3 | 5 / 0 / 2 | 5 / 0 / 2 |

Counts are Node test counters, including nested tests and test parents; they are not counts of distinct defects. Two `describe` suites are reported separately by the primary harness. The full [sanitized ledger](evidence/REL-00/matrix-ledger.json) records every test, outcome, runner-provided skip reason, run exit and available UTC window. There were no cancellations or deadline expiries. The head has more executed tests where the baseline stopped before defining later subtests.

A blank skip reason means the fixture supplies only a boolean skip; it is not an inferred pass or an invented explanation. Backend-specific cases, the disabled slow timing probes and the opt-in large upload are identified in the source and the exclusions below.

The S3 comparison was also run on all three server backends, extending the pinned CI SQLite-S3 step. All storage requests used the existing signed loopback stub, not a real object-store product.

The original FND-03 cases are the six API tests, five notification tests and four standalone configuration/scheduling/restart tests. Their expected API, notification, configuration and job snapshots are byte-identical between fixture commit `42fab506` and the candidate. Only `api.test.mjs` and `standalone.test.mjs` changed; `notifications.test.mjs` is untouched. The changes add a fetch deadline/body drain, share scheduling helpers, improve mask handling and wait for all scheduler probes to clean up; they do not change the original protocol expectations.

**Original FND-03 subset: 15 passed, 0 failed, 0 skipped for each revision on each of the four databases** (120 passing test executions in total). These are included in the primary matrix totals above, not additional tests.

### Supplementary Linux CI push evidence

These existing runs were independently checked from GitHub Actions metadata, checkout logs, per-database test output and Git tree/source comparisons. [Sanitized CI observations](evidence/REL-00/linux-push-evidence.json) retain the run identities, checkout commits, tree identity, passing fixture observations and candidate counters. They supplement the macOS ledger; they do not change its skips or replace it with invented passes.

- [Candidate run 53224675114, PR #31](https://github.com/andrewreid/vaultwarden/actions/runs/53224675114) succeeded. Its checked-out merge commit was `73dd7ec55dac565920103bfbd7e21e3a41335e95` (PR head `049f53b74b1970ffbe29b913e7953c253cf1f3ce`). Its full tree, `ae4e7408bb09c5f57023bfecda1e9782a3f49123`, equals the pinned candidate's tree. Both **BUS-01 push submissions and process origin** and **BUS-02 push submissions with WebSockets disabled** executed and passed on all four databases.
- [Baseline BUS-01 run 53133852840, PR #11](https://github.com/andrewreid/vaultwarden/actions/runs/53133852840) succeeded. Its checked-out merge commit was `88d3fe37d72610bcd6c599459e2aa7f898212a32` (PR head `6f91ed56eddd26572eaaf38e3a2ead8fcf92e5da`). BUS-01 executed and passed on all four databases. This used an **older harness revision and a test-equivalent application tree, not the exact `8c567d95` binary**. Against the pinned baseline, `src/config.rs` only adds `#[cfg(test)] mod tests;` and three test-only modules; all other production source and `Cargo.toml`/`Cargo.lock` are identical. The `bus-01*` expected files are unchanged between this run and the pinned candidate. This is scoped BUS-01 evidence, not an entire baseline-matrix equivalence claim.

| Candidate Linux primary matrix | Pass / fail / skip |
| --- | ---: |
| SQLite | 107 / 0 / 16 |
| PostgreSQL | 173 / 0 / 14 |
| MySQL | 102 / 0 / 21 |
| MariaDB | 102 / 0 / 21 |

These counts are the macOS candidate counters with the two Linux push fixtures passed instead of skipped. **Only baseline BUS-02 push with WebSockets disabled remains missing from the push comparison.** No such baseline outcome is inferred from BUS-01 or from the candidate result.

### Additional prerequisite checks

[Additional check results](evidence/REL-00/additional-checks.json) retain the sanitized counters and ignored-contract names. `cargo test --locked --features sqlite,mysql,postgresql --no-run --message-format=json` built the matching test executables, which were then run directly with `--test-threads=1`. The S3 test executable was built with `--features sqlite,mysql,postgresql,s3` and run with the `config::tests` filter.

| Check | Passed | Failed | Ignored / filtered out |
| --- | ---: | ---: | --- |
| Local unit and boundary suites, no S3 | 264 | 0 | 7 ignored |
| Configuration suite with S3 compiled | 68 | 0 | 0 ignored; 209 outside the selected filter |
| `database_bootstrap` integration suite | 13 | 0 | 0 |
| `provider_startup` integration suite | 27 | 0 | 0 |
| `availability_api` integration suite | 1 | 0 | 0 |
| `node --test tools/standalone-baseline/checks/*.test.mjs` | 18 | 0 | 0 |

The seven ignored unit tests comprise four PostgreSQL-bus fault-lab entry points and three database-server contracts. The latter are selected separately by the head database matrices; ignored entry points are not counted as unit-suite passes. The PostgreSQL bus is outside standalone selection and was not requalified here.

### Every observed result difference

[Result differences](evidence/REL-00/result-differences.csv) lists **every test whose status differs**, with backend, hierarchical test name, both statuses, classification, skip reason and available source location. There are 85 changed test/backend results: 15 comparison unavailable: earlier assertion prevented this subtest, 63 documented IAM-03/IAM-04 behavior, 7 internal contract unavailable on baseline.

Passing tests on both binaries use the identical current expectations, so their asserted recorded fields have no observed difference. The following are the first witnesses for changed completed comparisons; baseline assertions can stop the rest of a case before its remaining steps run.

| Changed comparison family | Baseline witness | Candidate expectation / documented owner |
| --- | --- | --- |
| Required mail, factor/challenge, issuance, refresh or required SQL failure | 400, 401, 500, or an incomplete/accepted 200, depending on the path | Uniform retryable 503; IAM-04 |
| Authoritative sync/profile/policy/contact failure probes | Empty/incomplete success, internal failure, or a state mismatch under the injected fault | Required reads return 503 and preserve required state; IAM-04 |
| Invalid unauthenticated approval input | Existing 400 status with a different rejection message | Uniform validation response; IAM-04 |
| OIDC callback after an identity is already present | 307 | 400 refusal; conditional state consumption in IAM-03 |
| OIDC access-token-only userinfo outage | Retry-After missing | Retry-After 5 and uniform service error; IAM-04 |
| Head-only database bootstrap, deployment-pool and authentication-state entry points | Skipped because no matching baseline test entry point exists | Passed where supported on the head; added coverage, not unchanged behavior |
| Subtests after an earlier failed baseline assertion | Not reached, rather than skipped by the runner | Executed on the head; the baseline comparison remains unavailable |

All changed completed comparisons are within the documented intentional changes. No unexplained default behavior difference was found in the exercised comparisons. This does not establish equality for unexecuted steps, skipped fixtures or unasserted fields.

A separate review reported that the two NUL-email subtests (`approval rejects NUL in the email` and `email factor rejects NUL in the email`) also pass identically on the baseline when earlier checks use soft assertions. This is reviewer-observed supplementary information, not a rerun here and not part of this ledger; the 15 unavailable-comparison rows remain unchanged.

A passing current-harness test on the older binary establishes that its exercised behavior is supported, even though its test source was added later. A head-only internal entry point that the baseline does not implement cannot establish that. A failed current expectation on the baseline is reported as a failure, even when it represents a documented intentional fix. Neither skips nor unexecuted remainder steps after an assertion failure are counted as passes.

## No additional service or required input

The [reproducible probe](evidence/REL-00/schema-and-startup.mjs) successfully started **both applications on every backend** with an environment containing only `DATA_FOLDER`, `WEB_VAULT_ENABLED=false`, `ROCKET_ADDRESS=127.0.0.1`, `ROCKET_PORT`, and, for the three server backends, the existing `DATABASE_URL`. It passes no inherited environment, PATH, new provider/HA selector, flag, signing material or policy input. Its working directory is disposable and empty. SQLite needs no database service; each server backend needs only its pre-existing application database. The baseline and head also create the same default path names. [Recorded results](evidence/REL-00/schema-and-startup.json) list the exact environment key set and default files.

Reproduce from the repository root with absolute binary paths and an empty disposable output directory:

```sh
export REL00_SCRATCH=/absolute/disposable/output-directory
export REL00_BASELINE_BIN=/absolute/baseline-vaultwarden
export REL00_HEAD_BIN=/absolute/head-vaultwarden
node docs/ha/evidence/REL-00/schema-and-startup.mjs sqlite
# Repeat sequentially with mariadb, mysql and postgresql.
```

The probe is an evidence procedure; it does not change the production code or existing harness. It cleans its temporary data and database container. Failures write a local private log; do not publish that log.

The standard harness independently restricts each child's environment in [`lib.mjs`](../../tools/standalone-baseline/lib.mjs): only executable/library search paths, the documented FND-03 loopback/data settings, web-vault opt-out, diagnostic access, raised fixture rate limits, logging and UTC are passed. It runs in an empty disposable directory, so there is no inherited `.env` or `config.json`. Individual failure, mail, OIDC, file and scheduler fixtures explicitly add their own settings. Those optional doubles are test inputs, not startup dependencies.

Source corroboration at the candidate: [`src/main.rs`](../../src/main.rs) still creates the application pool, starts local jobs, performs the existing U2F/passkey conversions and launches the existing Rocket state. Availability is a test-only module. [`src/provider.rs`](../../src/provider.rs) defaults to JSON/local/local/standalone; non-default selection is explicit and validated. Compiling the PostgreSQL bus introduces optional client-library dependencies but does not start a listener or require another service on the default path.

## No client change

Every original FND-03 API and notification snapshot passes on both revisions on all four backends, including registration/login/refresh, ciphers/sync, attachments/Sends, organizations, response security headers, both hub handshakes, account/organization fan-out and logout. The healthy identity cases also pass under the shared expectations. No client upgrade, new request field or new client flag was used. The failure-response changes are listed separately below.

The comparison proves the responses and fields that the fixtures assert. FND-03 records normalized status, content type, cache control and bodies; identity fixtures deliberately project the fields described by [IAM-01](IAM-01-authentication-state.md#fixtures). It does not prove every unrecorded header, every route or every released client version. IAM-04 deliberately changes failure responses while retaining the existing protocol's retryable-service-error path. Real CLI, browser, mobile, desktop and extension behavior was not requalified here.

## No schema conversion

`git diff 8c567d959512e6bd6aa7a90a06a1bba93afd5e40..a1d2bbb27308d4d0502031a9fe65112f7c7d123a -- migrations` is empty, across SQLite, PostgreSQL and the shared MySQL/MariaDB migration directory. Default startup still runs the upstream migration sequence and credential conversions. There is no campaign-specific standalone migration or extension table.

The probe compared a baseline-created fresh schema with a separately head-created fresh schema on **every backend**, then upgraded the baseline-created database with the head and reopened it with the baseline. All four stages reached `/alive`; the upgrade and reopen also returned the exact original cipher response, refreshed credentials and returned the cipher in sync. This used the same data directory and signing key during upgrade/reopen. No schema downgrade or operator conversion was performed.

| Database | Applied upstream migrations | Fresh baseline = fresh head = upgraded = reopened schema SHA-256 | Upgrade / baseline reopen |
| --- | ---: | --- | --- |
| sqlite | 71 | `b53ed48efe2c9e8fadca09530651191c0ddb8888db74a13136c648accffa00ab` | pass / pass |
| postgresql | 61 | `0daa8daac8ce85fd022a2bda45caa34c09594a1eb91de7aefb90f17a7a63c89d` | pass / pass |
| mysql | 70 | `65fc46fd767c7621e6dd6d34747e1b5ac65542cddd31294b12b406ad47db4c2f` | pass / pass |
| mariadb | 70 | `7159a20b8bc0f40d5d6b3675ad03460ea3638eca6d432c3aff4f3fa74d26c675` | pass / pass |

Schema capture uses sorted SQLite `sqlite_schema` DDL, PostgreSQL `pg_dump --schema-only --no-owner --no-privileges`, and sorted MySQL-family `SHOW CREATE TABLE` output. PostgreSQL comments/blank lines and random dump restriction markers are omitted; MySQL-family runtime AUTO_INCREMENT counters are omitted. Column definitions, indexes, constraints and application DDL remain in the comparison. Applied migration versions are compared separately, in order. The [probe source](evidence/REL-00/schema-and-startup.mjs) and [per-stage results](evidence/REL-00/schema-and-startup.json) specify the normalization and outcomes. Single start-to-ready observations in those results are diagnostic, not P0 measurements.

The rollback probe covers one fresh synthetic native-password account and cipher, its issued access/refresh credentials and sync. It is not a general downgrade guarantee for every historical U2F/passkey/SSO credential, deployment, optional feature or future schema. Preserve an installation backup before an actual upgrade; the gate's wider rollback order keeps one authority and never overlaps coordinated and unmanaged job runners.

## No manifest edit

The path-limited diff is empty for `Dockerfile`, `docker/`, `playwright/compose/`, `playwright/docker-compose.yml`, `playwright/package.json` and `playwright/package-lock.json`. These cover all existing Dockerfile, Compose, image-building, container entrypoint and package-manifest paths found in both trees. No existing deployment file needs editing to run the default candidate.

| Other changed manifest | Explanation |
| --- | --- |
| `tools/standalone-baseline/compose.yml` (new) | Test-only override: clears the three fixed database container names and publishes each database on an OS-assigned loopback port. No operator deployment change |
| `.github/workflows/standalone-baseline.yml`, `.github/workflows/fault-environment.yml` (new) | Test workflows. Not runtime dependencies or deployment manifests |
| `.github/workflows/build.yml` | Two path-filter additions make changes to the AVL-01 operation table trigger the tests that compare it. Build and deployment commands unchanged |
| `Cargo.toml`, `Cargo.lock` | BUS-03 adds optional PostgreSQL transport dependencies and UUID serialization when `postgresql` is compiled. Existing build invocations remain valid; no runtime service or selector is required by compiling the feature |

## Intentional fixes and documented side effects

These are recorded separately from unchanged compatibility. The table describes shipped behavior at the pinned candidate, not planned packages or a claim that every item was independently re-exercised here. Its 503 descriptions apply to mapped/exercised errors, not every possible database outage: a PostgreSQL connection that dies while a request holds it can still return 500 at this pin. [IAM-04 follow-up #39](https://github.com/andrewreid/vaultwarden/pull/39), merged after the pin, corrects that classification at `Error::auth_storage` boundaries; it is not part of these results.

| Changed behavior | Package / evidence | Reason | Classification |
| --- | --- | --- | --- |
| Failed admin save keeps the preceding live snapshot, diagnostics and matching CSS; successful storage precedes activation; requests during storage retain the preceding settings | [CFG-03](CFG-03-config-manager.md#failed-and-concurrent-changes) | Align active settings with a successful save | Intentional fix |
| Admin save/reset operations serialize through storage and activation; concurrent saves no longer overlap local writes | [CFG-03](CFG-03-config-manager.md#failed-and-concurrent-changes) | Give persistence and activation one order | Intentional fix; slow storage also delays later admin changes and can exhaust shutdown grace |
| A change cancelled after storage commits can retain the old live snapshot until a later successful change or restart | [CFG-03](CFG-03-config-manager.md#cancellation-and-ambiguous-outcomes) | Storage outcome can be ambiguous | Documented residual side effect; no atomic storage/activation promise |
| Conditional consumption admits one successful claimant for SSO authorization/state, challenge/protected-action state, email code/attempt state, TOTP step, Duo context and approval decision | [IAM-03](IAM-03-authentication-state-store.md#atomic-consumption) | Make consumption conditional on the state that was checked | Intentional fix |
| Concurrent changes to email/protected-action attempt state can refuse a correct submitted code; a subsequent attempt can succeed; overlapping wrong guesses need not increment twice | [IAM-03](IAM-03-authentication-state-store.md#atomic-consumption) | Verify against current attempt state | Documented concurrency side effect of the fix |
| A Duo context is returned only after successful deletion | [IAM-03](IAM-03-authentication-state-store.md#atomic-consumption) | Require successful consumption | Intentional fix |
| Unavailable pool or required account/device, membership, collection/assignment or organization-key lookup returns the uniform 503 instead of an authentication/missing-record response | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Separate unavailable authority from verified denial | Intentional fix |
| Known-device/prelogin, password/approval/API-key/passkey/SSO issuance and approval create/read/update require successful SQL decisions; required issuance reads/writes fail with 503 | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Avoid invented absence or incomplete issuance metadata | Intentional fix |
| Native/SSO refresh and OIDC state/callback/code operations return the uniform 503 on required SQL failure; a callback's binding cookie survives a failed SQL write | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Preserve retryable session behavior | Intentional fix |
| Transient OIDC transport/provider errors, provider `invalid_client`, YubiKey verification transport failure and required mail transport failure return 503; successful provider exchange caching remains | [IAM-04](IAM-04-outages-and-rejection.md#failure-classification) | Distinguish service/configuration failures from credential rejection | Intentional fix |
| Provider refresh exchanges no longer cache 503 failures; successful exchanges still use the existing cache. Temporary failures are reattempted, so recovery can happen sooner and the provider receives more requests during an outage | [IAM-04, Before and after](IAM-04-outages-and-rejection.md#before-and-after), provider-backed refresh row's Previously column; [`src/sso_client.rs`](../../src/sso_client.rs), `get_with` → `try_get_with` | Avoid retaining a temporary outage as the cached exchange result | Intentional fix with increased provider-call frequency during an outage. A separate review observed that a baseline hung/502 exchange kept the next healthy refresh, and a subsequent genuine `invalid_grant`, at 503; this observation is outside the retained ledger |
| Duo account lookup or context consumption failure returns 503 rather than 400 or fallback to default provider keys | [IAM-04, Before and after](IAM-04-outages-and-rejection.md#before-and-after), Duo second-factor row | Require successful account lookup and context consumption | Intentional fix |
| TOTP/email/WebAuthn/protected-action state and required replay-state failures return 503 | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Require authoritative factor evidence | Intentional fix |
| Recovery and factor removal read required policy before mutation; concurrent removals serialize; membership changes commit with removal and audit recipients are retained for the later event | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Keep policy, membership and factor changes coherent | Intentional fix |
| Required individual-item, sync/profile, policy/count and emergency-contact reads fail with 503 rather than incomplete success or invented absence; failed contact lookup preserves invitations | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Keep incomplete authority out of client replacement data and decisions | Intentional fix |
| Send/OTP authority and required access-count writes fail with 503; an ambiguous count write cannot be assumed safe to replay | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Separate unverified access from missing Send/rejection | Intentional fix; retry ambiguity remains |
| Retryable failures use JSON `temporarily_unavailable`, `Retry-After: 5` and no-store, including the 503 catcher | [IAM-04](IAM-04-outages-and-rejection.md#failure-classification) | One service-error representation across guards and handlers | Intentional protocol failure-response change |
| Malformed identifiers are checked before existence-dependent queries; login device identifiers containing NUL receive 400 on SQLite/MySQL/MariaDB | [IAM-04](IAM-04-outages-and-rejection.md#failure-classification) | Consistent input validation | Intentional fix; PostgreSQL already rejected that login input |
| Unexpected encoding/length/constraint errors can return 500 instead of 400; mapped transient DB errors return 503; oversized MariaDB packets return 503 if they lose the connection. At the pinned candidate, a held PostgreSQL connection dying can still return 500; the post-pin #39 fixes that classification | [IAM-04](IAM-04-outages-and-rejection.md#failure-classification) | Distinguish permanent unexpected storage errors and outages | Intentional failure-response change; generic MySQL-family diagnostics depend on recognized English prefixes |
| Required device mail is delivered outside a write transaction after required reads and before final save/issuance; final save failure returns 503 without credentials and a retry can deliver another notice; best-effort mail waits for successful save/reads | [IAM-04](IAM-04-outages-and-rejection.md#before-and-after) | Avoid holding a writer while waiting on mail and avoid premature side effects | Intentional fix with documented duplicate-mail side effect |
| New provider/HA input validation rejects invalid, unsupported, conflicting or unused opt-in inputs before storage; omitted defaults remain silent | [FND-05](FND-05-provider-rules.md#startup-order), [CFG-05](CFG-05-provider-selection.md#1-modes-and-selection) | Fail explicit unsupported requests safely | Intentional opt-in validation, not a new required input |
| Panic backtraces of job handlers contain scheduler-wrapper frames; production clock reads keep their former placement and count | [JOB-02](JOB-02-job-store.md#exceptions) | Preserve claim/handler ownership and enable controlled-clock tests | Accepted internal backtrace side effect; no normal-output or clock-semantic change |

CFG-02, BUS-02, IAM-02 and DB-02 describe compatibility-preserving extractions. AVL-02 is not production-wired at this candidate. FIL-01/FIL-02 are characterization evidence. BUS-03 is not selected by standalone startup. Their documentation adds no further default behavior change to the table above. CFG-05's later managed-mode behaviors, DB-03's planned newer-schema handling and other in-flight changes are excluded.

## Findings, missing evidence and stop conditions

| Finding / omitted qualification | Result and next evidence needed |
| --- | --- |
| Proposed P0 approval and measurements | **Unapproved and unmeasured.** The REL-00 gate/backlog text does not mention performance. [FND-02 applicability](FND-02-service-objectives.md#applicability) maps P0 to REL-00 and requires latency/startup comparisons plus N1/N5 local-delivery ratios to baseline. FND-02 is **PROPOSED**, its owners remain Pending and its release rule requires every applicable target to be owner-approved and measured as passing; OBS-01 carries that rule into evidence. No approval was recorded here. No 1,000-user / roughly 400,000-cipher workload, 50 req/s mix, measured p95/p99 window, repeated startup ratio or N1/N5 ratio measurement was run. Shared-host functional timing does not establish these objectives. |
| Remaining push comparison | Both push fixtures were skipped in the macOS ledger. The supplementary Linux runs above supply both candidate fixtures and baseline BUS-01 on a test-equivalent tree with an older harness. Only **BUS-02 push submissions with WebSockets disabled against baseline server code** remains missing. These functional fixture results do not establish the proposed N1/N5 baseline ratios. |
| libpq environment and SQLite recording error | Both native builds used the same libpq 19.0, versus 18.7 recorded by FND-03: that is a real environment deviation to accept or reproduce. FND-03's SQLite 3.53.2 is a **recording error, not a qualification gap**: baseline, fixture commit `42fab506` and candidate all lock `libsqlite3-sys` 0.40.0 with checksum `b06e69070b7e12262b0cd90832f0a7396f142a2b330181255562decf9f0c6215`; the verified archive/header contains SQLite 3.54.1. Both binaries used that source. Correct FND-03's record separately. PostgreSQL server 18.7 and MariaDB client 3.4.12 match the records. |
| Intentionally gated cases | The opt-in 526 MB upload was not run. Slow socket timing tests ran on SQLite, as CI pins; they were skipped on server backends. SQLite-only injected SQL/file failures do not establish those same faults on other engines. See every skip reason in the ledger. |
| Baseline coverage gaps | New internal provider/bootstrap/state entry points do not exist in the baseline. Later subtests blocked by a baseline assertion have no old outcome. No equality claim is made for either. |
| Broader original checks | Playwright, SDK vectors, real-client encryption, SSO with Keycloak, native apps, additional build-feature combinations, MSRV, clippy and release/container image builds were not rerun. This task ran the standalone harness and the local prerequisite checks listed above. `iam06` was deliberately not run, and no real profile was accessed. |
| Intentional changes | Owner acceptance is still required for the separately documented changes and residual side effects. No product fix is included in this evidence PR. |

No candidate functional test failed, no matrix was cancelled, and no undocumented default behavior difference was observed within the completed assertions. The findings above remain gaps, not passes. The full raw protocol/log streams are not published because they contain authentication and storage material even in synthetic tests.

The wiki's process/writer loss, bus/site partition, file-copy loss, policy-during-isolation and backup-rebuild exercises apply to their topology qualification. They were not executed as HA drills here. No writer election, old-writer fencing, cross-site RPO, distributed clock-boundary or claim takeover result is asserted. Ordinary-process restart, file operation, local scheduling and selected SQL interruption evidence is limited to the named standalone fixtures.

If a comparison exposes an unexplained default response/schema change, a fresh candidate test fails, or a required observation is skipped/unverified, stop the unconditional compatibility claim and retain the discrepancy. Never infer safety from an absent result or automatically replay an ambiguous mutation. Owner acceptance of intentional fixes is separate from supplying missing measurements.

## Retention and cleanup

The committed JSON/CSV records are the sanitized evidence retained with this qualification for the lifetime of its associated claim, until superseded evidence and any hold permit disposal. The repository owner is the custodian; OBS-04 still owns the operational retention policy. `rawSha256` values refer to original private outputs that were **not retained**, so those output digests cannot be independently verified. The ledger retains **no assertion messages**. Its sanitized counters and classifications can be reviewed and rerun from the pinned source, but the digests do not make the deleted outputs independently auditable. Supplementary Linux evidence links to the existing CI runs; no full CI log copy is committed. Only static test names, results, reasons, counts, source/build identities, schema hashes and available timing metadata are retained; no credentials, tokens, signed URLs, item contents or private server traces are included. The first baseline SQLite-S3 run and additional local checks have durations but no captured UTC start/finish pair; these are missing timeline observations, not zero-duration events.

All task-owned harness and probe containers, their writable database layers and fixture services were removed by their teardown paths. No task container or background process remains. No task-only volume or image was created: all three database images were already cached and retain their original digests. Other work's containers/images and shared VMs were left alone. The detached baseline worktree, wiki clone, four copied executables, private logs, build/test output and task temporary directory were removed. `cargo clean --target-dir <task-target>` removed 5,986 files / 2.9 GiB. The branch and these sanitized evidence files are the retained deliverable. The text-only correction downloaded CI logs into a separate disposable directory for inspection, then removed it; it created no container, worktree or build output.


## Remaining before the gate can be declared met

In increasing order of expected cost:

1. **Recorded by this correction:** retain the existing Linux CI push evidence and its exact tree/harness qualifications above. This does not manufacture a baseline BUS-02 result.
2. Obtain owner acceptance of the intentional changes and side effects, and approval of the applicable **PROPOSED FND-02 P0 targets**, including N1/N5. Approval was not recorded by this qualification.
3. Correct FND-03's SQLite version record; accept the common libpq 19.0 environment or reproduce with libpq 18.7.
4. Run the BUS-02 disabled-WebSocket push fixture against baseline server code on Linux.
5. Repeat the matrices and schema/startup probe on the **actual release commit**. The subsequently fetched `origin/main` at `80d1f7654acda816c7e436107f68c4a86f2859c4` includes #39 and DB-04 #17. DB-04 changes standalone behavior and expected files, so add its changes to the intentional table and qualify them rather than inheriting this pin's result. DB-03 #29 is not included in this record; account for its behavior and add its table rows when it enters the release commit. No results for those later changes are asserted here.
6. Measure the start-to-ready ratio between baseline and release candidate on one host.
7. Measure the applicable P0 N1 and N5 local-delivery ratios to baseline.
8. Run the P0 p95/p99 workload on controlled hardware with the approved targets and required observation window.

Heavy CI is excluded by the documentation-only PR's path filters; that is expected and supplies no new runtime qualification.
