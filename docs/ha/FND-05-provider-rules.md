# FND-05 · Provider selection and compatibility rules

[Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-05-define-provider-selection-and-compatibility-rules) · [Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#provider-boundaries) · [FND-01 fences](FND-01-failure-contracts.md#fences-and-recovery) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

This is a design contract. Source references describe [main at 1cd8a853](https://github.com/andrewreid/vaultwarden/tree/1cd8a8538993cdf198e5a66876066aae511140a2). New selectors, capabilities and admission checks below are requirements for later packages. No release gate is claimed.

## Boundaries and defaults

**With no new inputs, preserve standalone behavior bit for bit.** Every default below uses the existing installation. None adds a service, key, file, flag, table, migration, manifest edit or client change. Extract the local implementation first. CFG-05 owns runtime selection. Compiling an extension never selects it.

| Boundary and owner | Bootstrap selector and default | First extension |
| --- | --- | --- |
| CFG-02 · `ConfigStore` | `VW_PROVIDER_CONFIG=json` · `JsonFileConfigStore` loads, saves, resets and reports status through OpenDAL, with the current JSON and admin UI. | CFG-05 managed immutable JSON, then CFG-06 `postgresql` (`PostgresConfigStore`) with conditional revisions in CFG-07. |
| DB-02 · database bootstrap | Existing `DATABASE_URL` chooses the Diesel backend. Keep SQLite path defaults, MySQL/MariaDB and PostgreSQL pools and migrations. | Minimal independent connection to verify deployment before shared policy, then serialized migrations on the PostgreSQL writer (DB-03). |
| BUS-02 · `NotificationBus` | `VW_PROVIDER_BUS=local` · current authenticated and anonymous socket maps, messages, actor context and push behavior. | BUS-03 `postgresql` · dedicated writer session for `LISTEN/NOTIFY` per replica, local sockets retained. |
| JOB-02 · scheduler and `JobStore` | `VW_PROVIDER_JOBS=local` · existing process scheduler, schedules, opt-out and handlers. No distributed exclusion. | JOB-03/04 `postgresql` · persistent runs, renewable claims and fenced completion. |
| IAM-02 · proof and session issuance, IAM-03 · `AuthenticationStateStore` | `VW_PROVIDER_AUTH_STATE=sql` · existing native, MFA, passkey and configured OIDC flows with existing SQL state. Native-only needs no IdP. | Qualify the same `sql` provider for cross-replica challenges, sessions and revocation. Site-local transient state remains unqualified. |
| AVL-02 · `AvailabilityPolicy` | `VW_PROVIDER_AVAILABILITY=standalone` · preserve current guard, handler and worker decisions. | `verified` · operation-specific decisions using current dependency evidence, including isolation and re-entry (AVL-03/04). |

## Bootstrap inputs

Read once per server startup, before selecting or opening a store. Keep selectors out of saved JSON, shared revisions, admin forms, saves, resets and the default diagnostics payload. Restart to change selection. CFG-05 splits the existing dotenv step from builder population so startup can choose the path without loading config twice.

| Input | Rule |
| --- | --- |
| Environment | Resolve `ENV_FILE` (default `.env`) first. Load it once with `dotenvy::from_path`, retaining process values. Then read each key or its `_FILE` companion, including `VW_PROVIDER_JOBS_FILE`. Preserve direct strings, trim file contents, reject both forms together or unreadable files. Preserve missing default vs explicit dotenv errors (`src/config.rs:229-270`, `src/util.rs:466-496`, `src/config/tests.rs:285-328`). |
| Selection | Reserve `VW_PROVIDER_*` and `VW_HA_*` for these inputs. Reject unknown names in those namespaces and empty or non-Unicode inputs. Match selectors, profile and mode exactly against the listed lowercase values. Never use typed parse failure as absence. Omission selects each default independently. |
| Deployment | `VW_HA_PROFILE` defaults to `standalone`. HA values are `one-site`, `active-passive`, `active-active`. `VW_HA_CONFIG_MODE` defaults to `standalone` (writable JSON). `managed` requires JSON. `distributed` requires PostgreSQL config and REL-04 qualification. A profile states requirements and never fills missing selectors. Reject conflicting mode/store pairs and unused HA identity or revision inputs. |
| Authority | Use independent bootstrap for HA, managed policy, verified availability or any PostgreSQL **extension**. Require `VW_HA_DEPLOYMENT_ID`, `VW_HA_SITE_ID`, explicit `DATABASE_URL` and endpoint trust and credentials from bootstrap environment or mounted secrets. Reject policy attempts to replace bootstrap bindings. All PostgreSQL extensions use the same verified PostgreSQL database as the application. Site routes may differ. |
| Policy | For managed mode require `VW_HA_POLICY_REVISION` identifying the expected immutable release and a readable, valid JSON release at the existing `CONFIG_FILE` location. Check deployment, revision, effective global fingerprint, secret versions and exact signing PEM identity against trusted release inputs. Disable admin save **and** reset in the application before any memory or storage change. |
| Scope | Global policy includes canonical `DOMAIN`, identity rules, feature settings and schedules. Site bindings must reach the intended authority and file namespaces. Ports, scratch, pool sizing, logging and worker eligibility are replica settings. Neither local scope may weaken global policy. |

Keep legacy location and precedence when no independent bootstrap is needed. Resolve `CONFIG_FILE` from the environment or `DATA_FOLDER/config.json` after dotenv. Saved values override environment before defaults, including hand-written non-editable fields such as `database_url` (`src/config.rs:27-36`, `src/config.rs:315-359`, `src/config.rs:559-576`). Never open the default SQLite database just to read JSON.

**Implicit standalone JSON** retains optional absence and the existing error status plus environment/default behavior on parse or storage error, including S3 without support. Effective validation can still fail. An explicit `VW_PROVIDER_CONFIG=json` requires a working adapter and treats read/parse errors as fatal. An absent optional standalone file remains valid. Managed or distributed policy must load its required release. Never switch stores (`src/config.rs:273-289`, `src/config.rs:1622-1672`, `src/config/tests.rs:231-265`, `src/config/tests/s3.rs:1-37`).

### Build and selection errors

Keep the empty Cargo defaults and required backend feature. `sqlite` implies `sqlite_system`. The build maps database features and `s3` to cfg flags. URL dispatch rejects disabled backends (`Cargo.toml:22-48`, `build.rs:3-17`, `src/db/mod.rs:278-322`, `src/storage.rs:62-67`). Keep local adapters available on every supported build.

Gate optional PostgreSQL adapters and their dependencies separately with Cargo features `postgresql-config`, `postgresql-bus`, `postgresql-jobs`, each implying `postgresql`. Keep selector parsing unconditional. Reject a known but absent adapter with the boundary, provider and required feature, e.g. `JobStore postgresql requires feature postgresql-jobs`. Report connection failures as `JobStore postgresql unavailable`. Include the failing phase and a safe reason. Never log raw inputs, credentials, connection strings or payloads in new diagnostics.

**Fail before admission** means reject static selection errors before opening stores. Complete all required provider checks before the first scheduler start or public listener. On failure close provisional resources. Never call `schedule_jobs`, start claims, dispatch subscriptions, call `launch_rocket` or advertise readiness. No fallback, even with worker opt-out. A missing distributed store must never start independent schedulers.

| Startup failure | Exit |
| --- | --- |
| New selection, configuration or compatibility error | 12 |
| Selected provider unavailable after bounded startup retries, or independent migration failed | 1 |
| Unchanged standalone path | Preserve existing behavior, including dotenv exit 255 and unlimited database retries at zero (`src/config.rs:40-57`, `src/main.rs:535-543`, `src/util.rs:827-850`). |

## Capabilities and combinations

Each adapter declares a **closed set** of guarantees in addition to its boundary's baseline behavior. Require the listed subset **per boundary**, plus live evidence for the selected binding. An empty set (—) promises only the baseline. A feature flag, successful ping or another provider's guarantees cannot satisfy a missing capability.

| Capability | Meaning |
| --- | --- |
| D · durable | Acknowledged state survives restart and satisfies the profile's required copies. |
| S · shared | All admitted replicas use one authoritative state for the covered operations. |
| C · conditional | Atomic precondition and change, including expected revision, one-time consumption or unique claim. |
| F · fenced | Reject stale owner, generation or expired lease in the transaction that commits the work. |
| B · broadcast | Independent cross-process subscriptions for both hubs. Hints can be lost, duplicated or reordered. |
| W · writer | Verify the current authoritative history for reads and writes and distinguish commit readiness. Infrastructure elects and fences the writer. |
| M · managed | One verified immutable global release with application-enforced admin write prohibition. Supplied by managed configuration around JSON. |
| P · per-operation | Enforce FND-01 for each request, socket and worker using fresh evidence, denying on uncertainty. |

| Deployment | Config | Database | Bus | Jobs | Auth state | Availability |
| --- | --- | --- | --- | --- | --- | --- |
| Standalone defaults | — | — | — | — | — | — |
| One site | M | D S W | B | D S C F | D S C | P |
| Active-passive, serving side | M | D S W | B | D S C F | D S C | P |
| Active-active, each site | M | D S W | B | D S C F | D S C | P |

For each selected extension, add its HA column to the profile minimum even on one process. The adapter must declare and prove that set. Every PostgreSQL extension also requires D S W from the database. Local adapters declare —. The SQL auth adapter may claim D S C only with qualified shared replay protection. JSON alone cannot claim M, S or C. After REL-04 and repeated topology drills, distributed config replaces M with D S C plus coordinated activation.

| Combination | Decision |
| --- | --- |
| One process, any supported backend, implicit providers | Valid standalone, including PostgreSQL with no coordination features. |
| One process with managed JSON or PostgreSQL jobs alone | Valid with the respective bootstrap requirements and extension guarantees. Keep other defaults. Stop the legacy runner before enabling claims. |
| HA with managed JSON, PostgreSQL writer, PostgreSQL bus and jobs, qualified SQL auth and verified policy | Valid design for the initial gates when all checks pass. Require coherent attachment and Send namespaces, matching identity material and one origin. Active-active requires actual execution at both sites. |
| HA with writable local JSON, local bus or jobs, standalone policy, SQLite, unqualified MySQL or mismatched deployment | Reject. Opt-out, affinity and a shared directory cannot supply missing guarantees. A PostgreSQL adapter on another database also fails. |
| Active-passive standby | Private checks only. No migrations, public service or workers. Before activation fence the old side, verify joint recovery, promote if needed and repeat the full serving checks. Site ID or routing alone never grants authority. |

## Startup order

Preserve the standalone column for the default path. Purely local selections retain that order with selector validation at the dotenv step and the provider check before scheduling. Both paths use the same environment loader.

| Step | Current standalone order and invariant | Independent bootstrap order |
| --- | --- | --- |
| 1 | Install rustls provider, handle CLI early exits, print banner (`src/main.rs:73-79`, `src/main.rs:122-201`). | Same preamble. Read bootstrap inputs, validate selections, features and proposed rollout before side effects. |
| 2 | `init_logging` reads `CONFIG.log_level()`. Lazy config loads and validates before logger activation (`src/main.rs:228-232`, `src/main.rs:358-379`, `src/config.rs:40-57`). | Use redacted bootstrap logging to stderr. No access to lazy `CONFIG` here or from the minimal connection. |
| 3 | Check data folder, initialize or generate keys, check web vault, create temp directory in order (`src/main.rs:81-88`, `src/auth.rs:76-115`). | DB-02 opens a minimal connection from bootstrap inputs. Verify endpoint, deployment, active role, writer authority, required durability and upgrade compatibility **before migration**. DB-03 serializes schema and credential migration, U2F before passkey. Others wait unready and recheck. |
| 4 | Retry `DbPool::from_config`, dispatch URL, run backend migrations, build pool and set active type (`src/main.rs:535-543`, `src/db/mod.rs:197-247`). | Load only the selected store. Assemble, validate and activate the intended snapshot. Finish configured logging, data, key, web and temp checks. HA requires pre-provisioned identical PEM bytes and forbids per-node generation. Build the application pool against the verified binding without rerunning migrations. |
| 5 | Keep `schedule_jobs` **before** both credential conversions, including opt-out, empty schedules, registration order and spawned tasks (`src/main.rs:90-93`, `src/main.rs:653-762`). | Construct remaining providers without dispatch. Probe selected stores and establish subscription readiness. Check versions, capabilities, authority, policy, identity and storage together. Determine worker eligibility from active role, nonzero polling and current schedules. No claims yet. |
| 6 | After conversions, mount routes, attach pool and socket maps, ignite, set shutdown handling and launch (`src/main.rs:95-96`, `src/main.rs:574-618`). | Enable delivery and public listeners only after the check. Advertise readiness only when serving. Start eligible workers only after admission, including on re-entry. Recheck eligibility at each use. |

Moving conversions ahead of the standalone scheduler is a separate behavior change. For independent bootstrap, avoid connection helpers that read `CONFIG` (`src/db/mod.rs:249-263`, `src/db/mod.rs:324-329`). For a new shared database, require explicit provisioning against a verified empty target. Missing deployment identity alone never authorizes initialization.

### After admission

Follow the [FND-01 matrix](FND-01-failure-contracts.md#failure-matrix) for HA. Runtime degradation never changes selection. Keep liveness separate from readiness.

| Lost evidence | Required response |
| --- | --- |
| Bus alone | Continue durable writes, local hints and eligible origin push. Signal gaps, resubscribe, resync and check approvals separately. Subscribers suppress echoes and never republish or push. |
| Job store alone | Suspend Purge and Jobs, including batches and external submissions. Require fresh claims after recovery. Never switch to local scheduling. |
| Writer authority or isolation | Withdraw service, close stranded sockets and stop workers. Reverify authority, policy, keys and storage before re-entry. With verified authority but blocked commits allow only independently verified Read and existing Bytes, with degraded WS as in FND-01. |
| Files, identity dependency or stale policy | Apply all relevant fences by effect. Fence unsafe file operations and purges. Preserve permitted native use during IdP loss, never skip a factor. Deny work that needs fresh policy. |

## Version negotiation

Negotiate by explicit comparison at startup and re-entry. Use the trusted deployment release to pin a common target for HA. No peer discovery or new standalone metadata.

| Version | Acceptance test |
| --- | --- |
| Boundary contract | Each boundary starts at integer version 1. Require exact agreement between caller, adapter and any pinned fleet contract. Bump for incompatible semantics. Capabilities are checked separately. |
| Stored and wire formats | Keep standalone JSON unversioned and existing Diesel migration history intact. For shared state check actual schema and credential migration level, provider record formats and bus envelope version against the build's supported read/write sets. Allow only a documented migration from a recognized predecessor, then recheck. Never reinterpret unknown state as empty. A policy revision identifies content, independently of its format. |
| Fleet overlap | The trusted release lists allowed builds and pins deployment, provider choices, contract versions, schema, record and envelope write versions, policy and signing identity. Each replica and worker verifies that its build is listed, matches the pin and can read everything still in use. Emit only pinned formats. List different builds together only for an OBS-03 tested overlap including rollback. Otherwise drain and fence the old cohort before cutover. |

Missing or incompatible required evidence blocks admission. Check compatibility with remaining readers **before** changing shared formats. Fence a running incompatible replica and its workers before activation. Treat an unsupported incoming hint as a gap, never deliver it as a known event. Roll back only to a compatible build on the same authority. Incompatible schema recovery follows DB-03. Never overlap legacy and coordinated runners in either direction.

## Rust contracts

| Concern | Convention |
| --- | --- |
| Ownership | Define narrow crate-private traits beside their consumers in `config`, `api::notifications`, `jobs`, `auth` and `availability`. Keep DB bootstrap as explicit functions in `db`. Keep concrete driver types inside adapters. |
| Construction | Each extraction constructs its concrete local adapter directly from existing inputs. CFG-05 adds one startup match per selector, using a closed enum when multiple implementations ship. Pass selected instances through existing owners and Rocket state. No plugin registry, dynamic loading or per-request selection. |
| Execution | Sync for pure decisions, declarations and snapshot getters. Async for I/O and subscription lifecycle. Keep shared handles `Send + Sync` and spawned futures `Send`. Use existing blocking isolation for Diesel (`src/db/mod.rs:33-47`). Never hold a config lock across await. Use the caller's transaction for atomic checks and writes. |
| Errors | Return `Result<T, BoundaryError>` with a small boundary-local enum. Distinguish unavailable, incompatible, rejected and conflict where applicable. Preserve ambiguous commit outcomes for reconciliation. Map to `crate::Error` at the existing edge. Preserve standalone responses during extraction. HA maps dependency failures to retryable service errors, reserving credential rejection for verified failure (IAM-04). |

| Package | Contract to preserve or expose |
| --- | --- |
| CFG-02 | Keep `Config::load`, admin methods, synchronous `CONFIG` getters and their call sites unchanged (`src/config.rs:393-399`). Store owns persistence and status. Assembly and activation stay in config, then CFG-03's manager. Preserve memory-before-write, delete-before-reset, environment snapshot and CSS invalidation (`src/config.rs:1675-1714`, `src/config.rs:1779-1804`). Fix failed saves separately (`src/config/tests/admin.rs:219-250`). |
| DB-02 | Separate minimal connect and identity verification from migration and pool construction. Preserve `DbPool::from_config` as the standalone entry point. |
| BUS-02 | Publish, independent subscribe, readiness, gap and shutdown. Version internal envelopes with event ID, origin and recipient, including anonymous request ID. Preserve existing actor context and actual exclusions (`src/api/notifications.rs:358-370`, `src/api/notifications.rs:426-446`). Keep client frames unchanged. BUS-04 owns post-commit forwarding. |
| JOB-02 | Separate scheduling from claim, renew, complete, fail and recover. Preserve `JOB_POLL_INTERVAL_MS=0`. Shared runs use unique job, UTC occurrence and optional partition. Commit claim first. Check owner, increasing generation and expiry by database time inside every durable transaction and recheck before external effects. Evaluate emergency timeouts before reminders in shared mode. No exactly-once mail promise. |
| IAM-02 | Return stable identity, method, assurance and expiry from proof. Separate session issuance, current authorization and client decryption. Preserve responses (`src/api/identity.rs:61-130`, `src/api/identity.rs:706-732`). IAM-03 wraps SQL challenges and SSO state (`src/sso.rs:187-215`). Keep durable trust, stamps, membership and replay decisions authoritative. |
| AVL-02 | Evaluate an operation and supplied evidence synchronously. Keep probe I/O outside policy. Combine denials conservatively, including read routes with write effects. |

## Contract fixtures and REL-00

1. In each owner's test module write one generic suite over the trait with a fresh fixture factory per case. Use ordinary `#[test]` for pure decisions and `#[tokio::test]` for I/O. Instantiate the same suite for the default and every enabled adapter, including each DB backend for bootstrap. Only setup and cleanup vary. Isolate process-global environment tests as in `src/config/tests.rs:22-74`.
2. Assert the declared set independently. Run common behavior unconditionally and additional suites for each promised capability. Exercise stale claims, competing consumption, policy mismatch, lost/duplicate/reordered hints and independent outages. Keep local quirks in compatibility fixtures. Test disabled features, unknown selectors, unreachable stores and incompatible versions with **zero** worker starts, public binds or readiness. Never skip a requested provider because its service failed.
3. Run the [FND-03 baseline](https://github.com/andrewreid/vaultwarden/pull/4) with synthetic accounts. For each of `sqlite`, `mariadb`, `mysql`, `postgresql`, run `VW_BASELINE_BIN=/absolute/path/to/vaultwarden tools/standalone-baseline/run.sh <backend>` with the matching build. The harness controls the child environment and does not forward caller selectors. Use `VW_BASELINE_URL=http://127.0.0.1:8000 tools/standalone-baseline/run.sh postgresql` for an already configured disposable replica with matching domain and fixture settings. URL mode skips process-owned configuration, scheduling and restart checks. It cannot replace binary runs.
4. REL-00 requires unchanged `tools/standalone-baseline/expected/` and passing pinned standalone matrices, CFG-01 including S3 on/off, and the boundary fixtures. Record revision, feature sets including optional providers off, client versions, results and pre-existing failures. No snapshot regeneration to pass extraction. Review intentional fixes separately. Use FND-04 for cross-process failure evidence.

## Open decisions

| Accountable package | Remaining decision or evidence |
| --- | --- |
| CFG-05 | Specify trusted release metadata encoding and deployment, policy and key comparison inputs. |
| DB-02 | Specify the independent database identity proof used before migration. |
| DB-03 | Define migration serialization, supported predecessors and incompatible recovery. |
| CFG-06 | Define explicit blank-database enrollment for the PostgreSQL config store. |
| CFG-09 | Define revision preparation, strict activation and draining of stale replicas and workers. |
| BUS-04 | Reconcile per-event acting-device exclusions with FND-03 delivery to the acting socket and client-side `ContextId` handling. Preserve captured behavior in BUS-02. |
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
| Contract fixtures run across providers | [Rust contracts](#rust-contracts) and [Contract fixtures and REL-00](#contract-fixtures-and-rel-00) |
