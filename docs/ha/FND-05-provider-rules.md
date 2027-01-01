# FND-05 · Provider selection and compatibility rules

[Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-05-define-provider-selection-and-compatibility-rules) · [Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#provider-boundaries) · [FND-01 fences](FND-01-failure-contracts.md#fences-and-recovery) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

This is a design contract. Source references describe [main at 42fab506](https://github.com/andrewreid/vaultwarden/tree/42fab506d9ca7d6d5baff85678b47ab69cc5f7ad), before FND-05a. Those under [REL-00 parallel work rules](#rel-00-parallel-work-rules) describe the tree with FND-05a applied. New selectors, capabilities and admission checks below are requirements for later packages. No release gate is claimed.

## Boundaries and defaults

**With no new inputs, preserve standalone behavior bit for bit.** Every default below uses the existing installation. No new service, key, runtime file, flag, table, migration, deployment manifest change, client change or stdout/stderr/log line. Extract the local implementation first. CFG-05 owns runtime selection. Compiling an extension never selects it.

| Boundary and owner | Bootstrap selector and default | First extension |
| --- | --- | --- |
| CFG-02 · `ConfigStore` | `VW_PROVIDER_CONFIG=json` · `JsonFileConfigStore` loads, saves, resets and reports status through OpenDAL, with the current JSON and admin UI. | CFG-05 managed immutable JSON, then CFG-06 `postgresql` (`PostgresConfigStore`) with conditional revisions in CFG-07. |
| DB-02 · database bootstrap | Existing `DATABASE_URL` chooses the Diesel backend. Keep SQLite path defaults, MySQL/MariaDB and PostgreSQL pools and migrations. | Minimal independent connection to verify deployment before shared policy, then serialized migrations on the PostgreSQL writer (DB-03). |
| BUS-02 · `NotificationBus` | `VW_PROVIDER_BUS=local` · current authenticated and anonymous socket maps, messages, actor context and push behavior. | BUS-03 `postgresql` · dedicated writer session for `LISTEN/NOTIFY` per replica, local sockets retained. |
| JOB-02 · scheduler and `JobStore` | `VW_PROVIDER_JOBS=local` · existing process scheduler, schedules, opt-out and handlers. No distributed exclusion. | JOB-03/04 `postgresql` · persistent runs, renewable claims and fenced completion. |
| IAM-02 · proof and session issuance, IAM-03 · `AuthenticationStateStore` | SQL only, no selector · existing native, MFA, passkey and configured OIDC flows with existing SQL state. Native-only needs no IdP. | Qualify the same `sql` provider for cross-replica challenges, sessions and revocation. Site-local transient state remains unqualified. |
| AVL-02 · `AvailabilityPolicy` | `VW_PROVIDER_AVAILABILITY=standalone` · preserve current guard, handler and worker decisions. | `verified` · operation-specific decisions using current dependency evidence, including isolation and re-entry (AVL-03/04). |

## REL-00 parallel work rules

### FND-05a scope

**Merge one prerequisite PR first.** FND-05a is the configuration lead’s implementation follow-up to this document. It precedes the six parallel extractions, IAM-03, BUS-03 and JOB-03. It has no dependency on CFG-02 through CFG-05.

| FND-05a owns | Exact scope |
| --- | --- |
| `src/main.rs` | Add only `mod provider;`. |
| `src/provider.rs` | Define `pub(crate) enum Capability { Durable, Shared, Conditional, Fenced, Broadcast, Writer, Managed, PerOperation }` deriving `Clone, Copy, Debug, Eq, PartialEq`. Define `pub(crate) static INSTANCE_ID: LazyLock<uuid::Uuid>` initialized once with `uuid::Uuid::new_v4`. Use it for bus origin and job owner, fresh per process, with no setting or identity file (`Cargo.toml:137`). |
| `src/config.rs` | Extract the existing dotenv block into `fn load_dotenv()` (`src/config.rs:62-99`). In `ConfigBuilder::from_env` call `crate::provider::check_input_encoding()` and keep its result, call `load_dotenv()` once, then reject that result or the one of `crate::provider::check_standalone_inputs()` before builder population or reading saved config (`src/config.rs:269-279`). Preserve the lazy load and legacy errors. |
| `src/provider.rs` guard | `pub(crate) fn check_input_encoding() -> Result<(), String>` rejects non-Unicode process values. `pub(crate) fn check_standalone_inputs() -> Result<(), String>` accepts omission or the exact defaults `VW_PROVIDER_CONFIG=json`, `VW_PROVIDER_BUS=local`, `VW_PROVIDER_JOBS=local`, `VW_PROVIDER_AVAILABILITY=standalone`, `VW_HA_PROFILE=standalone` and `VW_HA_CONFIG_MODE=standalone`. Reject any supplied `VW_HA_DEPLOYMENT_ID`, `VW_HA_SITE_ID` or `VW_HA_POLICY_REVISION` and every unsupported value, even with worker opt-out. Return only field name and safe reason. Every build rejects `postgresql` as unsupported. For these new rejections only, config makes a best-effort write to stderr, never `eprintln!`, which panics without a reader, and then exits 12. Keep legacy config errors on stdout. |
| `tests/provider_startup.rs` | Run `CARGO_BIN_EXE_vaultwarden` in isolated environments. Store golden files in `tests/fixtures/provider_startup/`. Capture legacy behavior once from the pre-guard binary. Compare all of stdout, stderr and the exit status. Normalize only the banner version, log timestamps and the port in the readiness line. An intentional change to the banner or Rocket output updates the golden files. No new dependencies. |

The guard reads only those nine keys and their `_FILE` companions, in this order:

1. Check the 18 original process values for Unicode with `var_os` **before** dotenv, as `dotenvy` replaces a non-Unicode value when it has the same name. Hold any rejection.
2. Load dotenv. Its own errors keep priority.
3. Report the held rejection, else validate the effective values. Check presence with `var_os`. Preserve direct strings. A `_FILE` value must be a Unicode path and the contents UTF-8 before trimming. Reject both forms together, unreadable files and empty values. Ignore unrelated names including service links.

Panic message, source file, stream and exit status are part of the bit-for-bit contract. Internal backtrace frames (`RUST_BACKTRACE`) are not, as they already vary by toolchain and profile.

Scope any temporary `#[allow(dead_code, reason = "pending provider integration")]` to the unused declaration and remove it at first production use. An unconditional `expect(dead_code)` can fail when tests use the item (`Cargo.toml:355`, `.github/workflows/build.yml:47-49`).

| Startup fixtures | Expected result |
| --- | --- |
| Successful server | Gate with `#[cfg(sqlite)]`. Compare omitted and explicit defaults, dotenv, `_FILE`, service-link names and malformed JSON. Include a `JOB_POLL_INTERVAL_MS=0` startup transcript. Assert the line `[vaultwarden][INFO] Job scheduler disabled.` on stdout. On Unix only, use `std::process::Command` to run `kill -TERM <pid>` after readiness until the server acknowledges it, as it installs its handler concurrently, and verify graceful shutdown and exit 0 before a deadline (`src/main.rs:625-643`). |
| Rejections | Run on every build without a running database, including MySQL-only and PostgreSQL-only CI (`.github/workflows/build.yml:166-176`). Assert exit 12 before store access, jobs or public bind. Cover unsupported requests, invalid values, conflicts, unreadable files, non-Unicode process values that dotenv also sets, a closed stderr and `VW_PROVIDER_JOBS=postgresql` with polling on and off. |
| CLI | Pin successful `--version` and SQLite `backup`. With rejected input `--version` and SQLite-enabled `backup` load `CONFIG` and exit 12. Without SQLite, `backup` retains its unsupported-backup exit 1. `--help` exits 0. On Unix, drive `hash` on a pseudo-terminal through both prompts to exit 0, with a rejected input and with a missing explicit `ENV_FILE`, to show that it never reads `CONFIG`. These fixtures need the `script` command, from util-linux on Linux, to provide the terminal (`src/main.rs:123-202`, `src/util.rs:659-663`, `src/db/mod.rs:502-505`, `src/db/mod.rs:529-532`). |

### Extraction ownership

Develop in parallel after FND-05a and each package’s own prerequisites. **Use the order below only to break ties on shared-file conflicts.** A late package never blocks independent merges. Only JOB-02 and AVL-02 edit `src/main.rs` (JOB-02 first on conflict), limited to the listed changes (`src/main.rs:50-70`, `src/main.rs:91-97`). Any package adding documentation may add necessary exceptions to `.typos.toml`. Resolve allowlist conflicts by union.

| Order | Owner and files | Shared edits |
| --- | --- | --- |
| 1 | CFG-02 · `src/config.rs` and `src/config/` | Leave dotenv and the guard intact. |
| 2 | DB-02 · `src/db/` | Keep `DbPool::from_config` and its startup caller. |
| 3 | BUS-02 · `src/api/notifications.rs` and its submodules | Reuse the current socket maps and Rocket state. |
| 4 | IAM-02 · `src/auth.rs`, `src/api/identity.rs` and `src/sso.rs` plus their submodules | Leave guards and hub wiring alone. |
| 5 | IAM-03 · same files as IAM-02, after IAM-02 | Extract the SQL state store. |
| 6 | JOB-02 · `src/jobs.rs` | Add `mod jobs;`, move `schedule_jobs` and its imports, qualify the existing call in place. Keep `info!(target: "vaultwarden", "Job scheduler disabled.")` and the `job-scheduler` thread name. |
| 7 | AVL-02 · `src/availability.rs` | Add `#[cfg(test)] mod availability;` for the policy and table tests only. Cover bus loss, IdP loss with permitted native use and missing required MFA. AVL-03 enables production use and readiness, AVL-04 wires operation and worker fences. |

These packages add **no** selector readers, capability types, dependencies, output, Rocket state or policy wiring. Leave `src/provider.rs`, `src/error.rs`, `Cargo.toml` and `build.rs` untouched. Each provider trait uses `fn capabilities(&self) -> &'static [crate::provider::Capability]` returning `&[]` at REL-00. DB-02 uses an inherent method on `DbConnType`. IAM-03 declares capabilities on the state store. IAM-02 proof carries none. Keep consumers concrete and tests generic. No common provider trait.

Code moved to another module keeps its log target. Pass `target:` equal to the original module path on every moved `log` macro with an implicit target. Preserve existing explicit targets. New code on the default path logs nothing. Extended logging prints the target by default (`src/config.rs:827`, `src/main.rs:345-353`, `src/main.rs:654-664`).

**Exception, granted to JOB-02 by the campaign orchestrator.** JOB-02 also changes ten lines outside of its files: `Utc::now()` becomes `crate::jobs::now()` where a scheduled handler tells what is due. Seven are in `src/db/models` (`auth_request.rs`, `cipher.rs`, `event.rs`, `send.rs` twice, `sso_auth.rs`, `two_factor_duo_context.rs`), three in `src/api/core` (`emergency_access.rs` twice, `two_factor/mod.rs`). JOB-01 hands over tests of each handler at its limit, which need a controlled clock there. The server still reads the system clock at the same places. Reasons and conditions are in [JOB-02](JOB-02-job-store.md#exceptions).

CFG-05 alone extends the guard into runtime selection and startup wiring. Until integrated, new adapters run only in direct contract tests. A compiled adapter with incomplete guarantees still fails selection. Apply the FND-05a lint rule to unused declarations. Never deploy pre-guard binaries with these inputs.

## Bootstrap inputs

Read once at startup before opening a store. Exclude these inputs from saved JSON, shared revisions, admin edits and default diagnostics. Restart to change selection.

| Input | Rule |
| --- | --- |
| Environment | Resolve `ENV_FILE` (default `.env`) first. Load with `dotenvy::from_path` retaining process values. For each new key accept either a direct string or trimmed contents from its `_FILE` companion. Reject conflicts, unreadable files, empty or non-Unicode inputs. Check process values for Unicode before dotenv can replace them, and presence with `var_os` before parsing. Never treat an invalid value as absent (`src/util.rs:466-496`, `src/config/tests.rs:285-328`). |
| Selection | Read only `VW_PROVIDER_CONFIG=json`, `VW_PROVIDER_BUS=local`, `VW_PROVIDER_JOBS=local`, `VW_PROVIDER_AVAILABILITY=standalone` and the five `VW_HA_` keys below, including companions. Omission equals the explicit default. Match selector values exactly. Ignore unrelated names including `VW_HA_POSTGRES_SERVICE_HOST`. Validate the resulting combination against the profile even when selectors are omitted. A misspelled jobs key leaves `local`, which fails every HA profile. |
| Deployment | `VW_HA_PROFILE` defaults to `standalone`. HA values are `one-site`, `active-passive`, `active-active`. `VW_HA_CONFIG_MODE` defaults to `standalone` (writable JSON). `managed` requires JSON. `distributed` requires PostgreSQL config and REL-04 qualification. A profile states requirements and never fills missing selectors. Reject conflicting mode/store pairs and unused HA identity or revision inputs. |
| Authority | Use independent bootstrap for HA, managed policy, verified availability or any PostgreSQL **extension**. Require `VW_HA_DEPLOYMENT_ID`, `VW_HA_SITE_ID`, explicit `DATABASE_URL` and endpoint trust and credentials from bootstrap environment or mounted secrets. Reject policy attempts to replace bootstrap bindings. All PostgreSQL extensions use the same verified PostgreSQL database as the application. Site routes may differ. |
| Policy | For managed mode require `VW_HA_POLICY_REVISION` identifying the expected immutable release and a readable, valid JSON release at the existing `CONFIG_FILE` location. Check deployment, revision, effective global fingerprint, secret versions and exact signing PEM identity against trusted release inputs. Disable admin save **and** reset in the application before any memory or storage change. |
| Scope | Global policy includes canonical `DOMAIN`, identity rules, feature settings and schedules. Site bindings must reach the intended authority and file namespaces. Ports, scratch, pool sizing, logging and worker eligibility are replica settings. Neither local scope may weaken global policy. |

Keep legacy location and precedence when no independent bootstrap is needed. Resolve `CONFIG_FILE` from the environment or `DATA_FOLDER/config.json` after dotenv. Saved values override environment before defaults, including hand-written non-editable fields such as `database_url` (`src/config.rs:27-36`, `src/config.rs:315-359`, `src/config.rs:559-576`). Never open the default SQLite database just to read JSON.

**Standalone JSON**, implicit or explicit, retains optional absence and the existing error status plus environment/default behavior on parse or storage error, including S3 without support. Effective validation can still fail. Managed or distributed policy must load its required release. Never switch stores (`src/config.rs:273-289`, `src/config.rs:1622-1672`, `src/config/tests.rs:231-265`, `src/config/tests/s3.rs:1-37`).

### Build and selection errors

Keep the empty Cargo defaults and required backend feature. `sqlite` implies `sqlite_system`. The build maps database features and `s3` to cfg flags. URL dispatch rejects disabled backends (`Cargo.toml:22-48`, `build.rs:3-17`, `src/db/mod.rs:278-322`, `src/storage.rs:62-67`). Keep local adapters available on every supported build.

Use the existing `postgresql` feature and `#[cfg(postgresql)]` for all three PostgreSQL adapters. Include them in PostgreSQL images when implemented. Keep parsing unconditional in every build. No per-adapter features. Once CFG-05 adds runtime selection, a build without PostgreSQL reports `JobStore postgresql requires feature postgresql` for that request. A connection failure reports `JobStore postgresql unavailable`. Include the phase and safe reason only.

**Fail before admission.** Reject invalid new inputs and unsupported selections before opening stores. Until all checks pass, no `schedule_jobs`, claims, subscription dispatch, `launch_rocket` or public readiness. Never substitute another provider, even with worker opt-out. A missing job store must never start independent schedulers. Close provisional resources on exit.

| Independent startup outcome | Action |
| --- | --- |
| Invalid selection or required input, missing implementation, deployment or version mismatch, insufficient declared capabilities | Exit 12. |
| Required provider unreachable or migration failed | Retry transient connection failures only, then exit 1. Permanent connection or migration failure exits 1 immediately. |
| Reachable but passive, writer or required copies unverified, another migrator holds the lock | Stay alive and unadmitted. Recheck before proceeding. AVL-03 owns private liveness and readiness. Until available, wait without binding a listener. |

For independent bootstrap read `DB_CONNECTION_RETRIES` and `DATABASE_TIMEOUT` as positive integers from environment or file before shared policy. Use the first as total attempts per dependency and the second as seconds per connection attempt. Reuse the defaults in `src/config.rs:828-832` and spacing in `src/util.rs:846`. Reject zero here. Return errors to startup and use redacted best-effort stderr writes before logger activation. Do not rely on `retry_db`’s `warn!` before logger activation (`src/util.rs:827-850`, `src/main.rs:377-379`).

Default startup retains existing stdout, config exit 12, dotenv exit 255, pool exit 1 and unlimited database retries at zero (`src/config.rs:40-57`, `src/config.rs:236-262`, `src/main.rs:535-543`, `src/util.rs:827-850`).

## Capabilities and combinations

Declarations are static per implementation, independent of topology and health. Return a static slice in enum order. A profile requires a subset per boundary. An empty set (—) requires only baseline behavior. Check declarations first, then live evidence for the actual binding. Neither check can replace the other.

| Capability | Adapter guarantee |
| --- | --- |
| D · Durable | Persist acknowledged changes across restart. |
| S · Shared | Coordinate through one authoritative state across replicas. |
| C · Conditional | Atomically check and change a revision, consume once or claim a unique run. |
| F · Fenced | Reject stale owners, generations and expired leases in the committing transaction. |
| B · Broadcast | Independent cross-process subscriptions for both hubs. Hints may be lost, duplicated or reordered. |
| W · Writer | Check authoritative history for reads and writes separately from commit readiness. |
| M · Managed | Verify an immutable global release and block admin writes in the application. |
| P · PerOperation | Enforce FND-01 per request, socket and worker, denying on uncertainty. |

| Profile minimum | Config | Database | Bus | Jobs | Auth state | Availability |
| --- | --- | --- | --- | --- | --- | --- |
| Standalone | — | — | — | — | — | — |
| One site, active-passive serving side, active-active each site | M | D S W | B | D S C F | D S C | P |

Each selected extension must also meet its HA column on a single process. PostgreSQL extensions require D S W from the database. Managed configuration supplies M around JSON. After REL-04 and repeated topology drills, distributed config replaces M with D S C and coordinated activation. IAM-03 starts with `&[]`. Once IAM-05 proves shared replay protection, the qualified SQL implementation declares D S C in every profile. A standalone binding never gains HA eligibility from that declaration alone.

**Live evidence varies by topology.** AVL-03 checks the following at admission and AVL-04 enforces the [FND-01 fences](FND-01-failure-contracts.md#fences-and-recovery) at use.

| Evidence owner | Required evidence beyond declarations |
| --- | --- |
| DB-07 | Current writer, fenced old sessions and required durable copies for the [FND-02 profile](FND-02-service-objectives.md#profiles-and-fixed-assumptions). Infrastructure owns election and fencing. |
| FIL-02 | For attachments and Sends separately verify namespace, working credentials, cross-replica visibility and required copies. Fence Reserve, Upload, Grant, Bytes, Delete and Purge by effect. FIL-04 checks object versions. FIL-05 proves recovery, fencing of old credentials and signed URL behavior. |
| CFG-05 | Deployment, active release, secret versions and effective global policy match. NET-02 verifies signing identity. |
| BUS-03 and JOB-04 | Verify the dedicated subscription and job authority on the intended writer. Recheck live ownership in every durable batch. |

| Combination | Decision |
| --- | --- |
| One process, any supported backend, implicit providers | Valid standalone, including PostgreSQL with no coordination features. |
| One process with managed JSON or PostgreSQL jobs alone | Valid with the respective bootstrap requirements and extension guarantees. Keep other defaults. Stop the legacy runner before enabling claims. |
| HA with managed JSON, PostgreSQL writer, PostgreSQL bus and jobs, qualified SQL auth and verified policy | Valid design for the initial gates when all checks pass. Require coherent attachment and Send namespaces, matching identity material and one origin. Active-active requires actual execution at both sites. |
| HA with writable local JSON, local bus or jobs, standalone policy, SQLite, unqualified MySQL or mismatched deployment | Reject. Opt-out, affinity and a shared directory cannot supply missing guarantees. A PostgreSQL adapter on another database also fails. |
| Active-passive standby | Private checks only. No migrations, public service or workers. Before activation fence the old side, verify joint recovery, promote if needed and repeat the full serving checks. Site ID or routing alone never grants authority. |

## Startup order

Default startup adds only the silent input guard: it checks the encoding of the original process values before dotenv and validates the effective values after it. Preserve CLI exits before server bootstrap. `--version` and SQLite `backup` can already touch lazy `CONFIG` (`src/main.rs:130-135`, `src/util.rs:659-663`, `src/main.rs:187-197`, `src/db/mod.rs:503-505`). The independent sequence below applies only when argument handling returns.

| Step | Current standalone order and invariant | Independent bootstrap order |
| --- | --- | --- |
| 1 | Install rustls provider, handle CLI early exits, print banner (`src/main.rs:73-79`, `src/main.rs:122-201`). | After the banner CFG-05 checks the encoding of the original process values, runs the shared dotenv step once, then reports an encoding rejection or validates the effective inputs. Validate features, declarations and proposed rollout. Pass the inputs onward without reloading. |
| 2 | `init_logging` reads `CONFIG.log_level()`. Lazy config loads and validates before logger activation (`src/main.rs:228-232`, `src/main.rs:358-379`, `src/config.rs:40-57`). | Report bootstrap errors to stderr. Independent startup cannot touch lazy `CONFIG` before activation. |
| 3 | Check data folder, initialize or generate keys, check web vault, create temp directory in order (`src/main.rs:81-88`, `src/auth.rs:76-115`). | DB-02 opens a minimal connection from bootstrap inputs. Verify endpoint, deployment, active role, writer authority, required durability and upgrade compatibility **before migration**. DB-03 serializes schema and credential migration, U2F before passkey. Others wait unready and recheck. |
| 4 | Retry `DbPool::from_config`, dispatch URL, run backend migrations, build pool and set active type (`src/main.rs:535-543`, `src/db/mod.rs:197-247`). | Load only the selected store. Assemble, validate and activate the intended snapshot. Finish configured logging, data, key, web and temp checks. HA requires pre-provisioned identical PEM bytes and forbids per-node generation. Build the application pool against the verified binding without rerunning migrations. |
| 5 | Keep `schedule_jobs` **before** both credential conversions, including opt-out, empty schedules, registration order and spawned tasks (`src/main.rs:90-93`, `src/main.rs:653-762`). | Construct remaining providers without dispatch. Probe selected stores and establish subscription readiness. Check versions, capabilities, authority, policy, identity and storage together. Determine worker eligibility from active role, nonzero polling and current schedules. No claims yet. |
| 6 | After conversions, mount routes, attach pool and socket maps, ignite, set shutdown handling and launch (`src/main.rs:95-96`, `src/main.rs:574-618`). | Enable delivery and public listeners only after the check. Advertise readiness only when serving. Start eligible workers only after admission, including on re-entry. Recheck eligibility at each use. |

Moving conversions ahead of the standalone scheduler is a separate behavior change. For independent bootstrap, avoid connection helpers that read `CONFIG` (`src/db/mod.rs:249-263`, `src/db/mod.rs:324-329`). For a new shared database, require explicit provisioning against a verified empty target. Missing deployment identity alone never authorizes initialization.

### After admission

Follow the [FND-01 matrix](FND-01-failure-contracts.md#failure-matrix) for HA. Runtime degradation never changes selection or triggers fleet restarts. Keep liveness separate from readiness.

Apply [FND-02 policy rules](FND-02-service-objectives.md#policy-and-configuration-age) with their [mode limits](FND-02-service-objectives.md#applicability). In distributed mode pull on startup, periodically and on reconnect regardless of hints (A2). Fence every column on expiry (A1). Restart cannot reset age (A4). Managed releases follow A5. In **both modes**, verify the current revision or release before every re-entry, even after a short interruption (A7). Only then allow fresh claims.

| Lost evidence | Required response |
| --- | --- |
| Bus alone | Continue durable writes, local hints and eligible origin push. Signal gaps, resubscribe, resync and check approvals separately. Subscribers suppress echoes and never republish or push. |
| Job store alone | Suspend Purge and Jobs, including batches and external submissions. Require fresh claims after recovery. Never switch to local scheduling. |
| Writer authority or isolation | Withdraw service, close stranded sockets and stop workers. Reverify authority, policy, keys and storage before re-entry. With verified authority but blocked commits allow only independently verified Read and existing Bytes, with degraded WS as in FND-01. |
| Files, identity dependency or stale policy | Apply all relevant fences by effect. Fence unsafe file operations and purges. Preserve permitted native use during IdP loss, never skip a factor. Expired distributed policy fences all work. |

## Version negotiation

Negotiate by explicit comparison at startup and re-entry. Use the trusted deployment release to pin a common target for HA. No peer discovery or new standalone metadata.

| Version | Acceptance test |
| --- | --- |
| Boundary contract | Rust checks the in-process contract at build time. REL-00 versions only the BUS-02 envelope (`const ENVELOPE_VERSION: u16 = 1;` in `api::notifications`). CFG-05 adds `pub(crate) const <BOUNDARY>_CONTRACT_VERSION: u16 = 1;` in `src/provider.rs` for `CONFIG`, `DATABASE`, `BUS`, `JOBS`, `AUTH_STATE` and `AVAILABILITY`. Match the release pin exactly. Bump for incompatible semantics. |
| Stored and wire formats | Keep standalone JSON unversioned. DB-03 owns separate opt-in migration sets for extension tables. Never run those in the default PostgreSQL migration path. For shared state check actual schema and credential migration level, provider record formats and bus envelope version against the build's supported read/write sets. Allow only a documented migration from a recognized predecessor, then recheck. Never reinterpret unknown state as empty. A policy revision identifies content, independently of its format. |
| Fleet overlap | The trusted release lists allowed builds and pins deployment, provider choices, contract versions, schema, record and envelope write versions, policy and signing identity. Each replica and worker verifies that its build is listed, matches the pin and can read everything still in use. Emit only pinned formats. List different builds together only for an OBS-03 tested overlap including rollback. Otherwise drain and fence the old cohort before cutover. |

Missing or incompatible required evidence blocks admission. Check compatibility with remaining readers **before** changing shared formats. Fence a running incompatible replica and its workers before activation. Treat an unsupported incoming hint as a gap, never deliver it as a known event. Roll back only to a compatible build on the same authority. Incompatible schema recovery follows DB-03. Never overlap legacy and coordinated runners in either direction.

## Rust contracts

| Concern | Convention |
| --- | --- |
| Ownership | Narrow crate-private traits beside consumers in `config`, `api::notifications`, `jobs`, `auth` and `availability`. Explicit bootstrap functions in `db`. Keep driver types inside adapters. |
| Construction | Construct the local concrete type directly from existing inputs. CFG-05 adds one startup match per selector and closed enums for multiple implementations. No `dyn`, registry, dynamic loading or per-request selection. |
| Execution | Sync decisions, declarations and snapshot getters. I/O trait methods return `impl Future<Output = Result<T, E>> + Send`. Shared handles are `Send + Sync`. No `async-trait`. Use Diesel blocking isolation (`src/db/mod.rs:33-47`), the caller’s transaction for atomic writes and no config locks across await. |
| Errors | Use boundary-local enums for unavailable, incompatible, rejected, conflict and ambiguous outcomes as applicable. Preserve original `crate::Error` values and response mapping at legacy edges. For new plain errors use `Error::new` (`Simple`), no new variants (`src/error.rs:72-112`, `src/error.rs:134-141`). IAM-04 maps HA outages to retryable errors and reserves credential rejection for verified failures. |

| Package | Contract to preserve or expose |
| --- | --- |
| CFG-02 | Keep `Config::load`, admin methods, synchronous `CONFIG` getters and their call sites unchanged (`src/config.rs:393-399`). Store owns persistence and status. Assembly and activation stay in config, then CFG-03's manager. Preserve memory-before-write, delete-before-reset, environment snapshot and CSS invalidation (`src/config.rs:1675-1714`, `src/config.rs:1779-1804`). Fix failed saves separately (`src/config/tests/admin.rs:219-250`). |
| DB-02 | Separate minimal connect and identity verification from migration and pool construction. Preserve `DbPool::from_config` as the standalone entry point. |
| BUS-02 | Publish, independent subscribe, readiness, gap and shutdown. Version internal envelopes with event ID, origin and recipient, including anonymous request ID. Preserve existing actor context and actual exclusions (`src/api/notifications.rs:358-370`, `src/api/notifications.rs:426-446`). Keep client frames unchanged. BUS-04 owns post-commit forwarding. |
| JOB-02 | Separate scheduling from claim, renew, complete, fail and recover. Preserve `JOB_POLL_INTERVAL_MS=0`. Shared runs use unique job, UTC occurrence and optional partition. Commit claim first. Check owner, increasing generation and expiry by database time inside every durable transaction and recheck before external effects. Evaluate emergency timeouts before reminders in shared mode. No exactly-once mail promise. |
| IAM-02 | Return stable identity, method, assurance and expiry from proof. Separate session issuance, current authorization and client decryption. Preserve responses (`src/api/identity.rs:61-130`, `src/api/identity.rs:706-732`). IAM-03 wraps SQL challenges and SSO state (`src/sso.rs:187-215`). Keep durable trust, stamps, membership and replay decisions authoritative. |
| AVL-02 | Evaluate an operation and supplied evidence synchronously. Keep probe I/O outside policy. Combine denials conservatively, including read routes with write effects. |

## Contract fixtures and REL-00

| Owner | Proof |
| --- | --- |
| FND-05a | Run the startup fixtures above, including the `JOB_POLL_INTERVAL_MS=0` transcript with the original log target. |
| Each extraction | Write one generic suite per trait in the owning test module. Supply fresh fixtures per case. Use `#[test]` for pure decisions and `#[tokio::test]` for I/O. Run identical common cases for every enabled implementation and the bootstrap suite on each backend. Assert declarations, then exercise each promised guarantee. Keep local quirks in compatibility fixtures. |
| CFG-05 | Extend FND-05a’s negative tests for missing features, incompatible combinations and versions, unavailable providers and blocked startup. Assert zero worker starts, public binds or readiness until admitted. |
| Extensions | Run the common suite plus relevant concurrency and outage cases including stale claims, competing consumption, policy mismatch and lost, duplicate or reordered hints. Use FND-04 for cross-process faults. Never skip a requested provider because its service failed. |

Run the [FND-03 baseline](FND-03-standalone-baseline.md) with synthetic accounts using the [runner](../../tools/standalone-baseline/run.sh). Run `VW_BASELINE_BIN=/absolute/path/to/vaultwarden tools/standalone-baseline/run.sh <backend>` for `sqlite`, `mariadb`, `mysql` and `postgresql`. The harness controls child inputs. Use `VW_BASELINE_URL=http://127.0.0.1:8000 tools/standalone-baseline/run.sh postgresql` for a configured disposable replica with matching domain and fixture settings. URL mode skips configuration, scheduling and restart tests.

REL-00 requires unchanged [baseline expectations](../../tools/standalone-baseline/expected/) and passing pinned standalone matrices, CFG-01 including S3 on/off, FND-05a and local boundary suites. Record revision, build features with optional support on and off, clients, results and pre-existing failures. Review intentional fixes separately.

## Open decisions

| Accountable package | Remaining decision or evidence |
| --- | --- |
| CFG-05 | Specify trusted release metadata encoding and deployment, policy and key comparison inputs. |
| DB-02 | Specify the independent database identity proof used before migration. |
| DB-03 | Specify opt-in schema placement, migration serialization, supported predecessors and incompatible recovery. |
| CFG-06 | Define explicit blank-database enrollment for the PostgreSQL config store. |
| CFG-09 | Define revision preparation, strict activation and draining of stale replicas and workers. |
| BUS-04 | Reconcile per-event acting-device exclusions with [FND-03 delivery](FND-03-standalone-baseline.md) to the acting socket and client-side `ContextId` handling. Preserve captured behavior in BUS-02. |
| IAM-05 | Prove portable sessions and decide whether rotating IdP refreshes require coordination. |
| AVL-03 | Specify live evidence for authority, blocked commits and operation readiness. |
| OBS-03 | Publish tested build overlaps and rollback procedures. |

## Acceptance traceability

| FND-05 clause | Decision |
| --- | --- |
| Defaults and no new standalone service | [Boundaries and defaults](#boundaries-and-defaults) |
| Required capabilities and valid combinations | [Capabilities and combinations](#capabilities-and-combinations) |
| Bootstrap order | [Bootstrap inputs](#bootstrap-inputs) and [Startup order](#startup-order) |
| Version negotiation | [Version negotiation](#version-negotiation) |
| Missing requested provider fails before admission | [Build and selection errors](#build-and-selection-errors) and [After admission](#after-admission) |
| Contract fixtures run across providers | [Parallel work rules](#rel-00-parallel-work-rules), [Rust contracts](#rust-contracts) and [Contract fixtures and REL-00](#contract-fixtures-and-rel-00) |
