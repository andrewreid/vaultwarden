# CFG-05 · Provider selection and managed releases

[Configuration workstream](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration) · [Provider rules](FND-05-provider-rules.md) · [Field classification](CFG-04-config-classification.md) · [Database bootstrap](DB-02-database-bootstrap.md)

CFG-05 selects providers before reading policy and defines admission for immutable JSON releases. The package spans six PRs. The selection model resolves the bootstrap inputs and reports refusals before the store opens. Managed startup, admin integration and PostgreSQL bus activation each have their own delivery step.

| PR | Status |
|---|---|
| 1 Selection model, 2 Release assembly, 3 Database admission helpers | Merged |
| 4 Managed startup | Built, see [Managed startup](#11-managed-startup-pr-4). `VW_HA_CONFIG_MODE=managed` starts on PostgreSQL. |
| 5 Admin in managed mode | Built. The settings panel is read-only and save and reset return HTTP 409. |
| 6 Bus activation | Open |

## Decisions

| # | Question | Decision | Reason |
|---|---|---|---|
| D1 | Selection shape | Per-seam selectors validated against the profile. The profile never fills a selector. | FND-05 fixes this and the nine names. No new variables. |
| D2 | What triggers independent bootstrap | A non-default profile, mode or provider. Identity alone is an unused input. | FND-05 "Authority" row. |
| D3 | Database for independent bootstrap | PostgreSQL only. SQLite, MySQL and MariaDB exit 12. | Deployment identity exists only there (`DeploymentError::Unsupported`). |
| D4 | Identity form | Keep the database comment `vaultwarden deployment <id>`. The server never writes it. | Readable before any migration, not copied by a plain restore, not overridable per session (DB-03). |
| D5 | Managed release | The existing JSON at `CONFIG_FILE` plus one reserved key `"$release"`. `VW_HA_POLICY_REVISION=sha256:<hex>` pins the file bytes. | The trusted environment authenticates the exact release bytes through the digest. |
| D6 | Shared field source in managed mode | Release only, then build defaults. A Shared field set in the environment exits 12. | CFG-04 assigns Shared fields to the release. |
| D7 | Secrets in managed mode | Inline in the release, so the revision pin is the secret version. | Discharges FND-05's "secret versions match" with no new mechanism. Owner decision O2. |
| D8 | Override source | The process environment (with dotenv and `_FILE`) only. No site file. | One existing reader, no new format. |
| D9 | "Effective policy" | SHA-256 over canonical JSON of effective non-secret Shared values. | OBS-01 asks for a normalised non-secret global fingerprint. |
| D10 | Admin save/reset | The route returns HTTP 409. The `Config` method and the store also refuse the change. | The CFG-03 order (validate, store, activate) means no memory change is possible. |
| D11 | Bus TLS | The listener honours `sslrootcert`, `sslcert` and `sslkey` from the same URL. Unsupported parameters exit 12. | One trust source for both drivers, without an additional dependency. Owner decision O3. |
| D12 | Bus in release builds | Lab builds can activate the bus. Release builds require the DB-07 `Writer` declaration. | FND-05 requires D S W from the database for every PostgreSQL extension. Owner decision O1. |
| D13 | Where bootstrap runs | Inside the lazy `CONFIG` initialiser, before the store is read. | Standalone order, panics and exit codes stay byte-identical. |
| D14 | Pre-CFG-06 scope | Managed JSON on profile `standalone` is fully usable. HA profiles parse and are refused by the capability gate. | Each downstream package flips one declaration. |

## 1. Modes and selection

Bootstrap and config mode are derived from the nine FND-05 inputs. Each accepts a `_FILE` companion.

- **Bootstrap** is legacy or independent. A non-default profile, config mode or provider requires independent bootstrap and both identity IDs. Identity inputs on their own are refused as unused.
- **Config mode** is `standalone` (writable JSON, legacy precedence), `managed` (immutable release) or `distributed` (CFG-06).

| Input | Values | At CFG-05 |
|---|---|---|
| `VW_PROVIDER_CONFIG` | `json`, `postgresql` | `postgresql` exits 12 with `ConfigStore postgresql is not implemented` when compiled with PostgreSQL. |
| `VW_PROVIDER_BUS` | `local`, `postgresql` | `postgresql` after #28, subject to D12 |
| `VW_PROVIDER_JOBS` | `local`, `postgresql` | `postgresql` exits 12, not implemented (JOB-03/04) |
| `VW_PROVIDER_AVAILABILITY` | `standalone`, `verified` | `verified` exits 12, not implemented (AVL-03/04) |
| `VW_HA_PROFILE` | `standalone`, `one-site`, `active-passive`, `active-active` | HA values exit 12 at the capability gate |
| `VW_HA_CONFIG_MODE` | `standalone`, `managed`, `distributed` | `managed` works at package completion. `distributed` exits 12. |
| `VW_HA_DEPLOYMENT_ID`, `VW_HA_SITE_ID` | `[a-z0-9][a-z0-9-]{0,62}` | Required iff Independent, rejected otherwise |
| `VW_HA_POLICY_REVISION` | `sha256:` + 64 lowercase hex | Required iff managed, rejected otherwise |

Selection validation runs before any store opens.

1. Check encoding before dotenv, retaining the result until after dotenv runs. Then check effective presence, conflicts and file contents.
2. Value grammar.
3. Validate the mode/store pair. Managed requires `json`. Distributed requires `postgresql`.
4. Required and unused identity inputs.
5. Check feature support for all selected extensions and the PostgreSQL database required by independent bootstrap. A missing feature reports `<Boundary> postgresql requires feature postgresql`.
6. Implemented.
7. Capability gate.

A selection that passes these checks can read the independent database locator and connection limits (section 2). The locator is parsed as a `WriterUrl` there, and a `PG*` variable is refused right after.

### Capability gate

- Each implementation supplies a static capability declaration. [Selection](../../src/provider.rs) and `capabilities(&self)` both use the `pub(crate) const CAPABILITIES: &'static [Capability]` of the implementation. `Availability` is the exception: its module is only compiled for tests until AVL-03, so the selection has an empty declaration for `standalone`.
- A boundary must meet its FND-05 HA column if the profile is HA or the boundary's selection is non-default.
- If any PostgreSQL extension is selected, the database must declare D S W.
- `ManagedJsonRelease` declares `[Managed]`.
- A shortfall exits 12. For example, a database that declares durability and sharing alone yields `Bus postgresql needs Writer from Database, which postgresql does not declare`.

### Selection types in `src/provider.rs`

```rust
pub(crate) enum Profile { Standalone, OneSite, ActivePassive, ActiveActive }
pub(crate) enum ConfigMode { Standalone, Managed, Distributed }
pub(crate) enum ConfigProvider { Json, Postgresql }
pub(crate) enum BusProvider { Local, Postgresql }
pub(crate) enum JobsProvider { Local, Postgresql }
pub(crate) enum AvailabilityProvider { Standalone, Verified }
pub(crate) struct Independent {
    pub deployment_id: String, pub site_id: String,
    pub policy_revision: Option<Revision>,          // Some iff managed
    pub database: crate::db::bootstrap::WriterUrl,
    pub db_attempts: NonZeroU32, pub db_timeout: Duration,
}
pub(crate) struct Selection { pub profile: Profile, pub config_mode: ConfigMode, pub config: ConfigProvider,
    pub bus: BusProvider, pub jobs: JobsProvider, pub availability: AvailabilityProvider,
    pub independent: Option<Independent> }
pub(crate) struct Refusal { pub code: i32, pub reason: String }   // code is 12 or 1
pub(crate) fn resolve() -> Result<&'static Selection, Refusal>;   // replaces check_standalone_inputs
pub(crate) fn selection() -> &'static Selection;                   // OnceLock
pub(crate) fn refuse(r: Refusal) -> !;                             // best-effort stderr, then exit
pub(crate) const CONFIG_CONTRACT_VERSION: u16 = 1;                 // also DATABASE, BUS, JOBS, AUTH_STATE, AVAILABILITY
```

Startup matches exist only where two implementations are live.

- `SelectedConfigStore` holds either `JsonFileConfigStore` or `ManagedJsonRelease`. `Config.manager` becomes `ConfigManager<SelectedConfigStore>`.
- `SelectedBus<'a>` holds `LocalNotificationBus<'a>` or, under the `postgresql` feature, `&'a PostgresNotificationBus`.

### Independent startup sequence

Steps 2–6 run inside the `CONFIG` initialiser thread.

1. `main` installs rustls, handles arguments and prints the banner. `init_logging()` touches `CONFIG`.
2. `ConfigBuilder::from_env` checks encoding, loads dotenv and calls `provider::resolve()`. Selection errors go to stderr and exit 12.
3. Legacy bootstrap continues through its existing config load.
4. In managed mode, read the release, check its digest and `$release` metadata, validate keys, merge local overrides, build the configuration and run `validate_config`. Independent bootstrap with standalone config mode is refused. No selection gets that far before PR 6, which adds the legacy load and its refusal of saved JSON containing Bootstrap keys.
5. Activate the snapshot. All checks of a release come before this. None of them needs the database, so a server with a wrong release never connects to it. Then read the key at `rsa_key_filename`, which has to be the one that the release names. `initialize_keys` in step 7 uses these bytes and doesn't read the file again.
6. Call `db::bootstrap::admit(&independent)` (section 3). It connects with a bounded attempt, verifies the deployment, takes the DB-03 lock, verifies again, migrates and converts, then closes the connection. Then record `provider::Report`.
7. `main` activates logging and runs the data folder, key, web vault and temporary directory checks.
8. `DbPool::open_deployment(url, id)` opens the pool with `db_attempts`. Migrations have already completed.
9. If the PostgreSQL bus is selected, call `api::start_bus(...)` and wait for the subscription.
10. Log `Managed release … active`, then `schedule_jobs`, then `launch_rocket`.

`parse_args` sets `provider::OFFLINE_COMMAND` for `--version` and `backup`. The key and step 6 are then skipped, so those commands never connect or migrate. Both still need the pinned release, as `--version` prints that of the web vault in the configured folder. `--version` skips the validation of the settings, as it does for a standalone server.

### Standalone evidence

| Invariant | Test |
|---|---|
| Identical stdout, stderr and exit status, omitted versus explicit defaults | `tests/provider_startup.rs` goldens, byte-unchanged in the PR diff |
| No new connection or statement on any backend | `tools/standalone-baseline/run.sh sqlite\|mariadb\|mysql\|postgresql`, with `expected/bootstrap.*.json` unchanged |
| No new file | The `server` fixture checks the entries in `DATA_FOLDER` after start and stop, allowing SQLite to retain or retire its WAL sidecars |
| No new task | The unit test compares `selection()` to the default constant. New tasks run only in independent bootstrap or the PostgreSQL bus arm. |
| No response difference | FND-03 expectations and committed goldens for the standalone `/admin/diagnostics` key set and HTML digests, captured before the PR 5 follow-up. |
| No new log line | `server*.stdout` goldens |
| Panic on `ENV_FILE` plus `ENV_FILE_FILE` unchanged | Existing `conflict_on_the_dotenv_file_still_panics` (this is why D13) |

PR 1 records the passing `git diff --exit-code origin/main -- tests/fixtures tools/standalone-baseline/expected` check in its description. A PR can change an expectation only when its scope lists that file.

## 2. Bootstrap inputs

The bootstrap inputs are the four macro fields CFG-04 marks Bootstrap (`data_folder`, `database_url`, `db_connection_retries`, `database_timeout`), `ENV_FILE`, `CONFIG_FILE` and the nine provider inputs.

| Concern | Carried by |
|---|---|
| Store locator | `CONFIG_FILE`, else `DATA_FOLDER/config.json` |
| Identity expectation | `VW_HA_DEPLOYMENT_ID` |
| Release pin | `VW_HA_POLICY_REVISION` |
| Site identity | `VW_HA_SITE_ID` |
| Replica identity | `INSTANCE_ID` (random per process, no input) |
| Trust material | TLS parameters inside `DATABASE_URL` naming mounted files |

No new variables and no reclassification.

**Rules under Independent:**

- Process environment entries take precedence over dotenv.
- `KEY` and `KEY_FILE` together are a conflict.
- Read with the strict `provider::read_input`, never the panicking `get_env`.
- Independent bootstrap requires an explicit `DATABASE_URL`.
- `DB_CONNECTION_RETRIES` and `DATABASE_TIMEOUT` accept only ASCII digits and must be greater than zero. Omitted values use the macro defaults.

**The same keys elsewhere:**

| Where | Behaviour |
|---|---|
| Bootstrap field in a managed release | Exit 12 with `policy: database_url is a bootstrap input and can't be part of a release`. |
| Bootstrap field in saved JSON, Independent with standalone config | Exit 12 with the same text for `saved configuration`. |
| One of the nine names, any case, as a JSON key | Exit 12 |
| Unknown key in a release | Exit 12 with `policy: unknown field`. Omit the supplied key from the error, as in `OverrideError`. |
| Legacy bootstrap | Saved `database_url` overrides the environment. |

## 3. Deployment identity

**Form.** The database comment (D4). DB-02's single-slot collision and the owner-only write are accepted.

**Creation.** The operator runs, as the database owner:

```sql
COMMENT ON DATABASE <db> IS 'vaultwarden deployment <id>';
```

There is no enrol command. A server that could enrol itself would turn "wrong endpoint" into "newly enrolled endpoint", and the application role should not own the database.

**Comparison.** Byte-exact against `VW_HA_DEPLOYMENT_ID`. `db/bootstrap.rs` shares one SQL constant and one pure classifier between Diesel and the listener:

```rust
pub(crate) const DEPLOYMENT_QUERY: &str = "...";   // the existing statement
pub(crate) fn classify_deployment(comment: Option<&str>, expected: &str) -> Result<(), DeploymentError>;
pub(crate) fn admit(i: &Independent) -> Result<(), Refusal>;
```

**`admit`, per attempt:**

1. Connect on a helper thread with `recv_timeout(db_timeout)`.
2. Verify once before the lock (fail fast).
3. Run each migration, and then the conversions, in an `exclusively` of its own from #29. Each of these transactions checks that the database is the writer, takes the lock, checks that again together with the deployment, and then changes something.
4. Drop the connection.

What an attempt ends with decides how often there is another:

| The attempt | Then | Limit |
|---|---|---|
| found the lock taken | Waits for it, `MIGRATION_WAIT` at a time | None. The first attempt doesn't wait, so the message about it comes at once. |
| got no connection, or lost it, also in a migration | Connects again after a second | `DB_CONNECTION_RETRIES` such attempts, then `database: unavailable` and exit code 1 |
| found a standby or a read-only database (`MigrationError::NotWriter`) | Says so once and connects again after a second. It hasn't asked for the lock, or has given it back, and changed nothing. | `DB_CONNECTION_RETRIES` such attempts, then `database: not the writer` and exit code 1 |

Each limit has a count of its own. So an outage and the wait for a promotion can each take all their attempts, and the lock uses up none. A standby answers at once, so 15 attempts, which is the default, are about 15 seconds. Set `DB_CONNECTION_RETRIES` higher if a promotion takes longer, or have the server started again. Until the admission is done the server has no listener and no jobs.

The pool comes after the admission and has as many attempts again. Each waits for up to five seconds, or `DATABASE_TIMEOUT` if that is less. It refuses a standby too, and then ends with `Error creating database pool`.

A connection that is lost in a migration, or while it is stored, isn't a failed migration. PostgreSQL has rolled the migration back, or stored all of it if only the answer was lost, and the next attempt reads what is left to do. What counts is whether libpq still has the connection, and not the error. So a migration that fails by itself ends the start, also if its error is one about connections.

**Where it is checked:**

| Place | When | Cost |
|---|---|---|
| Bootstrap connection | Each start, before and inside the lock | Two catalog reads |
| Pool | `DbConnOptions::on_acquire`, new connections only, when Independent | One read per new connection |
| Bus listener and publisher | Every (re)connect, before `LISTEN` or `NOTIFY` | One read per session |
| Config store reads | CFG-06 reuses `classify_deployment` on its own connection | — |

Nothing is added per request. A mismatch on a pool connection discards it. A mismatch on a bus session drops it, logs one rate-limited `error!`, and leaves the bus degraded. Neither exits the process, because FND-05 says runtime degradation never changes selection.

**Restore, clone and fork.**
- A plain restore into a new database has no comment. The result is `Missing` and exit 12. The operator fences the old server, then enrols the database.
- `pg_restore --create`, a disk snapshot or a promoted standby carries the comment and passes. The operator must clear or replace it before any server is admitted. CFG-05 cannot detect this.
- Behind PgBouncer the comment read is of the real database, so identity works through poolers. The DB-03 lock does not.

**What it proves.** The database this session reached carries the marker the operator set. It does not prove that this is the only copy, that it is the writer (DB-07), or that the server is authentic (TLS). The value is not a secret.

## 4. Trust

**Model.** The bootstrap environment and its mounted files are the trust root. The release is trusted because the environment pins its bytes. Nobody writes shared policy at runtime in managed mode.

**CFG-05 implements:**

- The URL matrix below.
- Identity on every database and bus session.
- The bus uses the same validated `WriterUrl` as bootstrap.
- A refusal when any libpq `PG*` variable is set. Those overrides could change the effective libpq connection independently of the listener. PR 3 also sets `gssencmode=disable` in the managed libpq connection string.

**Documented as operator requirements:**

- Revoke `CONNECT` on the database from `PUBLIC`. Database connection access also carries the ability to send on the bus channel.
- The application role should not own the database.
- Use a direct or session-mode endpoint.
- Keep the release file mount read-only.

**Ruling on BUS-03 TLS (D11).** PR 6 builds the listener configuration from `WriterUrl`'s parsed values. `tokio-postgres` rejects `sslmode=verify-full` and the certificate parameters as URL options, so the listener must apply their semantics when constructing the Rust TLS configuration. A file path builds a root store exclusively from that PEM. Use the platform verifier for `system` and `with_client_auth_cert` for a client certificate. Hostname verification stays on.

**Supported `DATABASE_URL` matrix (Independent, enforced by `WriterUrl::parse`, exit 12 naming the parameter and never the value):**

| Part | Accepted |
|---|---|
| Scheme | `postgresql://` or `postgres://` |
| Host | Exactly one name, IP literal or Unix socket directory. No comma lists. |
| User, database | Both explicit |
| Password | In the URL, or none with a client certificate |
| `sslmode` | Required. `verify-full`, or `disable` only for loopback, `localhost` or a Unix socket |
| `sslrootcert` | Required with `verify-full`. Use `system` or an absolute path to a readable PEM with at least one certificate. |
| `sslcert`, `sslkey` | Supply both or omit both. Use absolute paths and an unencrypted PEM key. |
| `target_session_attrs` | Absent or `read-write` |
| Others allowed | `application_name`, `connect_timeout`, `keepalives`, `keepalives_idle`, `keepalives_interval`, `keepalives_count`, `tcp_user_timeout`, `channel_binding` |
| Refused | `options`, `service`, `passfile`, `sslpassword`, `sslcrl*`, `hostaddr`, `keepalives_retries`, `load_balance_hosts`, `gssencmode`, any unknown key |

`sslrootcert=system` requires libpq 16 or later. PR 3 exercised libpq 19, so confirm the minimum version with a test that connects using libpq 16. [PostgreSQL 16 release notes](https://www.postgresql.org/docs/16/release-16.html)

PR 6 owns the driver-acceptance test because BUS-03 introduces `tokio-postgres`. Exercise the listener parameters built from `WriterUrl` against the pinned driver.

## 5. Managed-mode refusals

Refusals before logger activation use the provider guard's stderr format, `Error loading config:\n  <reason>\n\n`. Public listeners and jobs require admission.

| Phase | Condition | Exit | Reason text |
|---|---|---|---|
| inputs | Not Unicode, both forms, unreadable, empty, unknown value | 12 | Existing texts |
| selection | Mode/store conflict, missing or unused identity or revision, or invalid grammar | 12 | `VW_HA_SITE_ID is required by VW_HA_CONFIG_MODE=managed` |
| selection | Feature missing, not implemented, capability shortfall | 12 | Section 1 |
| database | No explicit URL, not PostgreSQL, matrix violation, `PG*` set, zero retries or timeout | 12 | `database: DATABASE_URL parameter sslmode must be verify-full` |
| database | Unreachable, or the connection was lost, `db_attempts` times | 1 | `database: unavailable` (no driver text) |
| database | Not the writer, after `db_attempts` | 1 | `database: not the writer`. At the first attempt `The database isn't the writer, waiting until it is` |
| deployment | `Missing` | 12 | `deployment: the database has no deployment identity` plus the `COMMENT` statement |
| deployment | `Mismatch` | 12 | `deployment: the database belongs to another deployment` |
| migration | `Newer(v)` | 12 | `migration: the database has migrations this version doesn't know: <v>` |
| migration | No advisory locks | 12 | `migration: the database has no advisory locks, which servers need to share it` |
| migration | `Failed`, or a conversion fails | 1 | `migration: failed` |
| migration | `Held` | wait | `Another server is migrating the database, waiting until it is done`, repeated each `MIGRATION_WAIT` |
| policy | Release not found | 12 | `policy: no release at the configured location` |
| policy | Storage error | 1 | `policy: store unavailable` |
| policy | Digest ≠ pin | 12 | `policy: the release is not revision <pin>` |
| policy | Invalid JSON, missing or invalid `$release`, unknown metadata field, or a deployment, profile, provider or contract pin mismatch | 12 | `policy: release pins bus=postgresql, this server selected local` |
| policy | Unknown, Bootstrap or generated key, null value, or missing explicit path field | 12 | `policy: attachments_folder must be stated in a release` |
| policy | Shared field in the environment or invalid local value | 12 | `policy: SIGNUPS_ALLOWED is shared policy and can't be set in the environment` |
| policy | Unsupported `s3://` path, or proxy variable set while `http_request_block_non_global_ips` is true | 12 | `policy: HTTPS_PROXY would bypass http_request_block_non_global_ips` |
| policy | `database_conn_init` isn't empty | 12 | `policy: database_conn_init isn't supported on a managed server` |
| policy | A `validate_config` error, or an invalid `log_level` | 12 | `policy: invalid effective configuration: <setting>` |
| key | No file at `rsa_key_filename` | 12 | `signing key: no file at rsa_key_filename, and a managed server doesn't create one` |
| key | Digest ≠ `$release.signing_key` | 12 | `signing key: the file at rsa_key_filename isn't the one that the release names` |
| key | Storage error | 1 | `signing key: the file at rsa_key_filename can't be read` |
| key | The named file isn't a key | 1 | `signing key: the file at rsa_key_filename isn't an RSA key` |
| inputs | `_FILE` of a Site, Replica or Bootstrap setting isn't a regular file | 12 | `DATABASE_MAX_CONNS_FILE must name a regular file, as it is read more than once` |
| bus | Identity mismatch at start | 12 | `error!`, then exit |
| bus | No subscription within the BUS-03 deadline | 1 | `Bus postgresql unavailable` |
| pool | Open fails after `db_attempts` | 1 | Existing `Error creating database pool` |

**The DB-03 switch.** Managed admission refuses unknown newer migrations. The legacy path warns and continues. The same goes for a database without advisory locks. CFG-05 takes no dependency on the transaction-pooler redesign.

**Release `$release` object** (`#[serde(deny_unknown_fields)]`, all fields required):

```json
{ "format": 1, "deployment": "prod-eu",
  "profile": "standalone",
  "providers": { "config": "json", "bus": "local", "jobs": "local", "availability": "standalone" },
  "contracts": { "config": 1, "database": 1, "bus": 1, "jobs": 1, "auth_state": 1, "availability": 1 },
  "signing_key": "sha256:<hex>" }
```

`signing_key` is the SHA-256 of the exact bytes of the PEM file at `rsa_key_filename`, as `sha256sum` prints it. The bytes count and not only the key, because the server derives another key from them.

**Admin surface in managed mode:**

| Route | Behaviour |
|---|---|
| `POST /admin/config`, `POST /admin/config/delete` | HTTP 409 with the existing error JSON shape and message `Configuration is managed by release <revision>. Deploy a new release to change it.` |
| `GET /admin` | Settings form, Save and Reset not rendered. A panel shows deployment, site, revision, fingerprint and providers. No setting values in the HTML. |
| `GET /admin/diagnostics` | Managed diagnostics add an `ha` object with mode, profile, IDs, revision, fingerprint, providers, names of locally set fields and the verdict of the [file storage check](FIL-03-upload-delete-recovery.md#startup-check). |
| `GET /admin/diagnostics/config` | Secret fields become `***` or null. DerivedSensitive fields use the privacy mask. |
| `POST /admin/config/backup_db`, `POST /admin/test/smtp`, user and organisation routes | Unchanged |

**Reachability.** `manager.save` and `manager.reset` are `pub(super)` and called only by `Config::update_config` and `Config::delete_user_config`. The two routes above are their only callers. Each layer enforces immutability independently.
- The route returns 409 before it prepares an update.
- The `Config` method returns `Err` before validation.
- `SelectedConfigStore::Managed` returns `Err` from `save` and `delete`, and the CFG-03 order guarantees the snapshot is untouched.

## 6. Site and replica overrides

**Managed assembly** is a pure function in `src/config/release.rs`:

```rust
pub(super) fn assemble(release: Release, env: ConfigBuilder, boot: &Independent) -> Result<ConfigBuilder, ReleaseError>;
```

1. `schema::validate_release(&policy)` requires known keys in Shared, Site or Replica scope and refuses generated fields and null values. A `generated: bool` on `schema::Field` identifies computed fields.
2. Split `env` by scope. Any Shared field present is an error. A non-empty `INVALID_ENV_VARS` is an error.
3. `apply_site_overrides(policy, local_env_as_map)`, the CFG-04 helper, unchanged.
4. Deserialise, then set the four Bootstrap fields from `boot` and `DATA_FOLDER`.
5. `ConfigManager::activate(builder, store, Loaded)`, a new constructor that builds and validates with no store read and no fallback.

**Rulings:**

- **Source.** The environment is the only local source. The override helper accepts both local scopes. The Site field `dns_prefer_ipv6` is `Free`.
- **Shared base validation** is step 1, which the helper left to CFG-05.
- **Null.** Rejected in a release. The environment cannot express null.
- **Fleet defaults.** A release can supply defaults for Site and Replica fields. The environment can override them.
- **"May differ by site but must be verified".** No new consistency class. The only such binding in CFG-05 is `database_url`, and its verifier is the identity check. File gateways and ingress ranges stay Shared and `MustAgree` until FIL or NET packages bring a verifier.
- **Invariant.** Effective Shared values depend only on the release bytes and the build. The release must explicitly supply the Shared fields whose defaults derive from `DATA_FOLDER`, which are `icon_cache_folder`, `attachments_folder`, `sends_folder`, `templates_folder`, `rsa_key_filename`.
- **CFG-04 owner rulings.** CFG-05 needs none. All seven stay at the conservative proposal, including `log_level` as Shared.

**Effective policy.** `sha256:` + hex of SHA-256 over `"vaultwarden-policy-fingerprint-v1\n"` followed by compact JSON of a `BTreeMap` with one entry per Shared field. A non-Secret field contributes its effective value. A Secret field contributes a boolean indicating presence. It is exposed in the startup log line (target `vaultwarden::provider`), the `ha` diagnostics object, and `provider::report()`. The same revision can have different fingerprints on builds with different defaults. Someone who reads the fingerprint and knows the other inputs can confirm a guess about a DerivedSensitive value.

**Demonstration:**

- The `two_sites_with_distinct_bootstrap_have_identical_policy` unit test uses the same release in two environments with different Bootstrap, Site and Replica values. It compares all Shared fields and the fingerprint.
- The black-box test in `tools/fault-environment/cfg-05.test.mjs` uses one enrolled PostgreSQL instance and two `pg-proxy` endpoints. Site A and site B use different `DATABASE_URL`, `VW_HA_SITE_ID`, ports and pool sizes. Both start and return equal fingerprints and `/api/config` responses with distinct site IDs.
- The test also checks that changing a Shared field with a matching pin changes the fingerprint, setting `SIGNUPS_ALLOWED` in site B's environment exits 12, and a third proxy reaching a different deployment exits 12.

## 7. Scope line

**At package completion.** Managed JSON on profile `standalone` with PostgreSQL is usable. Startup emits a warning that managed mode awaits REL-01 qualification. The environment template continues to document standalone use.

**Available after qualification.** The PostgreSQL bus (lab builds only, D12) and the HA profiles (refused until the declarations exist).

| Package | Plugs in |
|---|---|
| CFG-06 | Add `SelectedConfigStore::Postgres(..)` and wire `ConfigProvider::Postgresql` to it. Reuse `classify_deployment`. |
| CFG-07 | `Revision` becomes the store's revision and replaces the byte digest for distributed mode. |
| JOB-03/04 | Add `PostgresJobStore::CAPABILITIES` and match on `selection().jobs` in `schedule_jobs`. Apply the job-store extension migrations after core migrations as described in [JOB-03](JOB-03-persisted-runs.md). |
| AVL-03 | Enable `availability`, build `Availability` from `selection().availability` and read `provider::report()` for readiness. |
| DB-07 | Its evidence lets `DbConnType::Postgresql` declare D S W in all builds. Its check for the writer is part of the admission and of the pool, see [section 3](#3-deployment-identity). |
| PR 5 or 6 | Declare the `Writer` capability of the database in `src/provider.rs`. CFG-05 owns this declaration, and DB-07 the evidence for it. |
| No package yet | `DATABASE_CONN_INIT` on a managed server. The admission would need the statements of the prepared release, and run them on its own connections before it verifies the deployment, and so before it takes the lock of DB-03. Both have to hold for what the statements leave behind, such as another `search_path`. |
| IAM-05 | The auth-state store declares D S C |
| NET-02 | Add `web_release` to `$release`. It inherits `signing_key` and the refusal to create a key from PR 4, and does not introduce them. |
| OBS-02/03 | Add `$release.builds` and export `Report`. |

## 8. Hand-off ledger

| Source | Obligation | Disposition |
|---|---|---|
| FND-05 | Runtime selection, one match per selector, closed enums | PR 1, PR 4, PR 6 |
| FND-05 | Bootstrap input rules; unused inputs rejected | PR 1 |
| FND-05 | Feature and unavailable error texts | PR 1 (feature), PR 4 and PR 6 (unavailable) |
| FND-05 | Fail before admission; exit table | PR 4 |
| FND-05 | Retries and timeout as positive integers before policy | PR 1 (parse), PR 3 (use) |
| FND-05 | Capability gate; declarations then live evidence | Gate in PR 1. Live evidence goes to AVL-03, DB-07 and FIL-02. |
| FND-05 | Evidence: deployment, release, secret versions, policy match | PR 2 and PR 4. Secret versions are covered by the pin (D7). |
| FND-05 | Startup step 3: role, writer authority, durability before migration | Endpoint, deployment and upgrade compatibility in PR 3. DB-07 checks for the writer before and after the lock is taken, and PR 4 has the server wait for it, see [section 3](#3-deployment-identity). Fencing and synchronous durability remain preconditions of the infrastructure. The lock proves neither. |
| FND-05 | Managed must load its release; never switch stores | PR 2, PR 4 |
| FND-05 | A5 overlap | CFG-05 supplies revision and fingerprint. Measurement is OBS-02. |
| FND-05 | A7 re-entry | Checked at every start (PR 4). AVL-04 owns verification on re-entry without restart and needs a fleet source for the intended release. |
| FND-05 | Contract version constants, matched to the pin | PR 1 (constants), PR 2 (compare) |
| FND-05 | Release lists allowed builds, schema, envelope | Deferred to OBS-03. `deny_unknown_fields` makes older builds refuse a release that carries them. |
| FND-05 | Negative tests; zero workers, binds or readiness | PR 1, PR 4 |
| FND-05 | Open decision: release encoding and comparison inputs | Section 5 |
| CFG-02, CFG-03 | Store selection; block save and reset; a failed load fails | PR 2, PR 5, PR 4 |
| CFG-03 | Interrupted write of the JSON file | Managed releases are immutable. The standalone follow-up stays open. |
| CFG-04 | Proxy variables as outbound policy | PR 2 refuses variables that would bypass the shared block. |
| CFG-04 | Check the override source's scope; validate the shared base | PR 2 |
| CFG-04 | Express "verified site binding"; verify file namespaces | Rejected as a schema class (no verifier yet). Fields stay Shared. Live namespace proof is FIL-02. |
| DB-02 | Call the steps and map exits; connect limit; redaction; close the migration connection | PR 3, PR 4 |
| DB-02, DB-03 | Identity mechanism final before use | Comment accepted (D4), conditional on #29 merging with that section approved |
| DB-03 | Verify, migrate and convert inside `exclusively`; map `Newer`, `Failed`, `Held` | PR 4 |
| DB-03 | Refuse or fence older servers before migrating | AVL-03 and OBS-03 own this check because it requires fleet membership. |
| BUS-02, BUS-03 | Bus selection point; `INSTANCE_ID` lint | PR 6. #28 already removes the lint exemption. |
| BUS-02, BUS-03 | Uniform `ENABLE_WEBSOCKET` | PR 2 reads this Shared field only from the release. |
| BUS-03 | Connection matrix, credentials, endpoint tied to the deployment | PR 3 (matrix), PR 6 (TLS, identity per session) |
| FIL-02 | Uniform attachment and Send limits | By construction (Shared) |
| FIL-02 | `s3://` on a build without S3 | PR 2 for managed mode. Standalone is unchanged. |
| AVL-01 | Block managed edits | PR 5 |
| AVL-01 row K | PEM identity, web release, compatible build and schema | Deployment and contracts in CFG-05. PEM in PR 4. Web release is NET-02. Build and schema are OBS-03. |
| AVL-02 | Construct `Availability` from the selector | Selector parsed in PR 1. Construction is deferred to AVL-03, because the module is `#[cfg(test)]` on `main` and nothing consumes it. |
| OBS-01 | Intended versus applied release; non-secret fingerprint apart from local settings | `Report` and the `ha` object (PR 4, PR 5) |
| CFG-04, CFG-05 | Name the setting that failed effective-configuration validation, reject non-Unicode Shared environment input, and retain the `client_kdf_iter` warning | PR 4 |
| CFG-05 | Decide how to preserve non-Unicode `DATABASE_URL`, `DB_CONNECTION_RETRIES` and `DATABASE_TIMEOUT` as errors when dotenv can replace them | PR 4 |
| CFG-05 | Reconcile `activate` with `SKIP_CONFIG_VALIDATION` for offline commands | PR 4 |
| DB-02, CFG-05 | Account for libpq home-directory defaults such as `~/.pgpass` and `~/.postgresql/`. Bound bootstrap so at most one connection attempt remains unfinished. | PR 4 |
| CFG-03, OBS-01 | Document that the fingerprint excludes the values of Secret-classed paths and include the revision in the store refusal text | PR 5 |
| BUS-03 | Test driver acceptance and construct listener TLS settings from the parsed `WriterUrl` | PR 6 |
| DB-07 | `keepalives_count` is accepted now. `tokio-postgres` calls it `keepalives_retries`, and the listener of BUS-03 translates it in the URL. A listener configuration that is built from the parsed `WriterUrl` has to do so too, and leave zero to the system. | PR 6 |
| DB-07 | The TCP defaults of `for_libpq` aren't in the URL that the listener gets, so it needs limits of its own for a peer that says nothing. | PR 6, BUS-05 |

## 9. Work breakdown

| PR | Purpose | Files | Depends on | Acceptance tests | Faults the tests must catch | Size |
|---|---|---|---|---|---|---|
| 1 Selection model | Parse the nine inputs into `Selection`; gates; contract constants; every non-default still exits 12, with precise reasons | `src/provider.rs`, `src/config.rs` (one call), `tests/provider_startup.rs` | None | Table test over every value and combination; standalone goldens byte-equal; feature-off builds | Profile fills a missing selector; misspelt key accepted as HA; capability gate skipped; unused identity accepted; zero retries accepted | ~450 lines |
| 2 Release assembly | `Release`, digest, `$release`, key validation, `assemble`, fingerprint, `ManagedJsonRelease`, `SelectedConfigStore`, `ConfigManager::activate`; not wired | `src/config/release.rs` (new), `schema.rs`, `store.rs`, `manager.rs`, `config.rs` (macro helpers), `src/config/tests/` | None (takes plain expected-pin structs). Parallel with 1 and 3. | Store contract suite on both variants; two-site unit test; classification golden with `generated` | Environment Shared value honoured; unknown or null key ignored; digest compared after parsing; fallback to defaults on load error; Secret value in the fingerprint; `save` reaching the file | ~700 lines |
| 3 Database admission helpers | `WriterUrl`, `PG*` refusal, bounded connect, shared identity SQL and classifier, pool `on_acquire` identity check | `src/db/bootstrap.rs`, `src/db/mod.rs`, `src/db/tests.rs` | None. Parallel with 1 and 2. | Matrix table test and pool test against a database with a wrong comment | `sslmode=require` accepted; multi-host accepted; parameter value echoed in the error; identity check skipped for new pool connections; check run in standalone | ~350 lines |
| 4 Managed startup | `admit`, the `Config::load` branch, the `main` pool path, `Report`, exit mapping, and the decision on dotenv replacing non-Unicode bootstrap inputs | `src/provider.rs`, `src/config.rs`, `src/main.rs`, `src/db/bootstrap.rs`, `tests/managed_startup.rs` (new), `tools/fault-environment/cfg-05.test.mjs` (new) | 1, 2, 3, **#29** | Every row of the section 5 table; two-site black-box; baseline unchanged on four backends | Migrate before verify; verify outside the lock only; pool opened on mismatch; jobs or listener before refusal; driver text on stderr; `--version` connects | ~900 lines |
| 5 Admin in managed mode | 409 on the two routes; settings panel; `ha` diagnostics; support projection | `src/api/admin.rs`, `src/config.rs`, `settings.hbs`, `diagnostics.hbs`, `src/config/tests/admin.rs` | 2 (unit), 4 (black-box) | Both routes 409 with file bytes and the snapshot `Arc` unchanged; no secret in the HTML; standalone goldens equal | Route guard removed (store still refuses); store guard removed (route still refuses); a secret rendered; `ha` key present in standalone | ~250 lines |
| 6 Bus activation | `SelectedBus`, `start_bus`, TLS from parsed `WriterUrl`, identity per session, shutdown | `src/provider.rs`, `src/api/notifications.rs`, `notifications/postgres.rs`, `src/main.rs`, `src/db/mod.rs` (lab declaration), `tools/fault-environment/run.sh` | 1, 3, 4, **#28** | Driver-acceptance test; lab build with two replicas delivering across; release build exits 12; private CA accepted and a wrong CA refused; comment changed under a live listener | Local fallback when the bus is unavailable; identity checked only at start; platform roots used despite `sslrootcert`; bus admitted in a release build | ~400 lines |

PRs 1, 2 and 3 can merge independently. PR 4 joins their interfaces once DB-03 lands. It removes the temporary managed refusal, adds `OFFLINE_COMMAND` and `Report`, and uses the adapters' capability constants. When `Independent.database` becomes a `WriterUrl`, update the equality derives on `Independent` and `Selection` because `WriterUrl` has no `PartialEq`. PR 6 requires BUS-03 and updates the bus capability declaration.

## 10. Risks, contradictions and owner decisions

**Risks.**

| Risk | Mitigation |
|---|---|
| A clone that carries the comment passes identity | Follow the DB-02 operator procedure and require DB-07 writer evidence. |
| A replica signs with another key than its peers | The release names the digest of the key, and a managed server never creates one. |
| Two drivers with different TLS behaviour | One URL, the matrix, and the driver-acceptance test |
| #29 changes shape (opt-in refusal, pooler handling) | Use exhaustive matches in `admit` for the DB-03 API. |
| Secrets in the release file | Apply the same handling as for `config.json` and keep the release mount read-only (O2). |
| Managed services where the admin role cannot comment | LAB-01 must verify enrollment before REL-01. |
| The migration wait runs before the logger exists | Messages go to stderr with the DB-03 texts |

### Contract differences
1. FND-05 assigns secret version matching to CFG-05. The backlog assigns compatible secret versions to NET-02.
2. FND-05 calls logging replica-local. CFG-04 classifies `log_level` as Shared.
3. BUS-03 assigns activation to CFG-05. FND-05 requires the DB-07 `Writer` declaration for production activation.
4. AVL-02 assigns construction of `Availability` to CFG-05. AVL-03 enables its test-only module in production.
5. FND-05 step 3 requires writer and durability checks before migration. The responsible packages, DB-07 and AVL-03, follow CFG-05.
6. DB-03 originally applied newer-schema refusal to standalone PostgreSQL. O10 preserves the legacy startup path and requires managed admission to refuse.
7. FND-05 has a permanent failure to connect end the start immediately. PR 4 retries it as one that may pass, see its [limits](#limits).
8. FND-05 describes a format-independent content identity. D5 pins the release bytes, and the fingerprint identifies effective policy independent of the release encoding.

### Owner decisions

| # | Question | Decision | Tradeoff |
|---|---|---|---|
| O1 | Admit the PostgreSQL bus in release builds before DB-07? | Lab builds only. | Admitting earlier lets BUS-04/05 and LAB-01 use real startup sooner, but ships a bus whose writer binding nothing has qualified. |
| O2 | Secrets inline in the release, or by reference (`{"file": …}`) or `_FILE` environment? | Inline for now. | References keep the release non-secret, but secret agreement across replicas is then unverified until NET-02. |
| O3 | Listener TLS: honour URL certificate parameters, or platform trust only? | Honour the URL. | Platform-only needs no listener change, but the CA must be baked into the image and named again for libpq, and client certificates are unsupported. |
| O4 | Managed mode on SQLite or MySQL with file-only identity? | No. | Allows single-node managed installs, but "mismatched deployment" cannot be checked there. |
| O5 | `sslmode=disable` to non-loopback hosts (service mesh)? | No. | Mesh encryption would replace application-level endpoint authentication. |
| O6 | A Shared field in the environment: refuse or warn and ignore? | Refuse. | Warning eases migration of existing manifests and can leave stale variables in them. |
| O7 | Proxy variables in managed mode | Refuse unless the release sets `http_request_block_non_global_ips` to false. | Always allowing the variables can weaken shared policy. Always refusing them blocks sites that require an egress proxy. |
| O8 | `log_level` replica-local (FND-05) or Shared (CFG-04)? | Shared for now. | Local control eases debugging one replica; the syntax can enable credential-bearing traces. |
| O9 | HTTP status for refused save and reset | 409. | 403 or 405 are equally workable; it is only a contract for tests and the admin page. |
| O10 | When does an unknown newer migration block startup? | Managed admission refuses. Standalone and other legacy startup warn and continue. PR 4 owns this mapping. | An old standalone server can start against a newer schema after warning. |

## 11. Managed startup (PR 4)

### What it does

A managed server needs PostgreSQL, a release, and the signing key. To try one:

1. The owner of the database enrols it with the `COMMENT` statement of section 3.
2. Create the key, for example with `openssl genrsa -out rsa_key.pem 2048`, and give every replica the same file.
3. Write the release, with the digest of the key in `$release`.
4. Start each replica with `VW_HA_CONFIG_MODE=managed`, `VW_HA_DEPLOYMENT_ID`, `VW_HA_SITE_ID`, `VW_HA_POLICY_REVISION=sha256:<digest of the release>`, `CONFIG_FILE` and `DATABASE_URL`.

Once it is admitted it logs this, before it schedules a job or opens its port:

```
[vaultwarden::provider][INFO] Managed release sha256:… active: deployment prod-eu, site west, policy sha256:…, set locally: database_max_conns
[vaultwarden::provider][WARN] Managed mode isn't qualified for production yet, see REL-01
```

| Part | Where |
|---|---|
| The branch for an independent bootstrap, and the checks of its environment | `Config::load` and `ConfigBuilder::from_env`, `src/config/release.rs` `start` and `check_environment` |
| Admission to the database | `src/db/bootstrap.rs` `admit`. `Turns::of_deployment` has the identity that each turn checks. |
| `Report`, `OFFLINE_COMMAND` and the log line | `src/provider.rs` |
| The signing key | `take_signing_key` in `src/config/release.rs`, `accept_signing_key` and `initialize_keys` in `src/auth.rs` |
| The pool | `src/main.rs` `create_db_pool`, `DbPool::open_deployment` |

### Decisions

- **The signing key is pinned by the release.** FND-05 asks for its exact identity against a trusted input, and the release is the only one that all replicas share. The design left this to NET-02, which now inherits it. Without it a missing key could be refused, but not another one. The format stays 1, as no start ever accepted a release without the field.
- **The release and the key come before the database.** The first design admitted the server first, so one with a wrong pin migrated the database and only then refused to start. Everything about a release is now checked before the server connects: the pin, the metadata, the contracts and the settings. So is the signing key, as a server without it can never serve. The server keeps the bytes that it verified and signs with them, so a file that changes in between makes no difference.
- **`DATABASE_CONN_INIT` is refused.** Only the pool would run these statements. With `SET search_path = tenant` the admission migrated one schema, and the server then looked for its tables in the other. The hand-off is in section 7.
- **The environment is read strictly.** A standalone server ignores a variable that isn't valid Unicode, panics on `KEY` next to `KEY_FILE`, and lets dotenv replace the first. A managed one refuses each of these, for every setting, `CONFIG_FILE` and `ENV_FILE`. It looks for values that aren't Unicode before dotenv, and reports them after, as PR 1 does for the nine inputs.
- **Nothing comes from the home directory.** libpq gets `passfile`, `sslcrl` and, unless the URL has a client certificate, `sslcert`, each with a path below `/dev/null`. Nothing can be there on a Unix, and libpq takes that for a file that is missing. This works with every version, where `sslcertmode=disable` needs libpq 16 and an older one refuses it. The listener doesn't read the home directory. Neither driver checks a revocation list.
- **One attempt at a time.** After `DATABASE_TIMEOUT` the admission waits until the driver has given up, and only then counts the attempt as failed. If that takes more than `DATABASE_TIMEOUT` and five seconds in addition, it ends with `database: unavailable` instead of trying again.
- **The key file of a client certificate** has to be one that libpq accepts: a file that only its owner can access, or that belongs to root and that its group can read. Otherwise the refusal names `sslkey`.
- **A refusal never has the text of the driver, of a storage service, or a value.** Messages about the data folder and the key have the name of the setting in place of the path, as an `s3://` path can have credentials. `Config::database_url` returns `postgresql://***`.
- **The setting that isn't valid is named**, which comes from the text of the error that `validate_config` returns. A test has each of its checks, so that a new text without a name shows up there only if its check is added too.

### Compatibility

A standalone server behaves as before, with the same output, files, statements and connections. `tests/fixtures` and `tools/standalone-baseline/expected` are unchanged. `VW_HA_CONFIG_MODE=managed` was refused with exit code 12 until now.

### Limits

- **No `DATABASE_CONN_INIT`.** A release that sets it is refused, because the admission doesn't run it, see the decisions.
- **The folders are only checked after the admission.** A replica without its data folder, web vault or temporary folder migrates the database and then ends, as `main` checks these where it does so for a standalone server.
- There is no limit on a statement once the server is connected, other than those that DB-03 sets for each step.
- **The check for the writer is one for its role.** It can't tell two writable servers apart, so the one that was replaced has to be fenced, see [DB-07](DB-07-writer-changes.md).
- **A connection that is lost in the conversion of the second factors** can still end the start with `migration: failed`. The code for it panics if it can't read them, as on a standalone server, and a release build can't go on after that. Nothing is stored then, and the next start converts them. Migrations and everything else in the admission are tried again.
- **A wrong password looks like a database that can't be reached**: `database: unavailable` with exit code 1, after all attempts. FND-05 has only transient failures tried again, and a permanent one end the start at once. libpq reports both as text without an SQLSTATE, in the language of the server, and Diesel passes on nothing else. The attempts are limited by `DB_CONNECTION_RETRIES`, and the server isn't admitted meanwhile. The same goes for a database or a role that doesn't exist.
- **The dotenv file can still be shown in one case.** dotenv reports a line that it can't parse with its text, and a value with a NUL byte ends in a panic that has it. A standalone server shows both, as before. A managed one only names the last line of the entry, if it knows by then that it is managed: from the environment of the process, or for a line that can't be parsed also from a line above it. If `VW_HA_CONFIG_MODE` is only in the file, and at or below the line that can't be parsed or anywhere in a file with a NUL byte, nothing has said so, as dotenv stops there. So set it in the environment of the process. A NUL byte in a file that can only be read once, such as a pipe, is shown too. The same goes for every error if the mode itself comes from a pipe by `VW_HA_CONFIG_MODE_FILE`, as only the selection may read that, which comes after dotenv.
- **The check for a dotenv error understands the mode as the selection does**: both decode, trim and compare it with the same code. A mode that the selection takes for `standalone` shows the line as before this package. Any other content hides it, also where the selection will refuse it, such as `Managed`, an empty file or one with a byte-order mark. Such a server never starts, and may have been meant as a managed one. If the file can't be read there is no mode to go by, and the line is shown.
- **A setting can't come from a pipe.** The nine inputs of the selection, `CONFIG_FILE` and `ENV_FILE` can have a `_FILE` that is one. They are read once, with two exceptions. If the mode comes from a regular file, the check for a dotenv error reads it, and then the selection does again. And the message about a configured dotenv file that doesn't exist reads `ENV_FILE` again, as it did before this package. Each Site, Replica or Bootstrap setting is read again, so a managed server refuses it.
- Each replica runs the local jobs, as standalone servers on one database do. Nothing selects the store of JOB-03 yet.
- The diagnostics revisions are local to the process. Startup serves only after the loaded release matches the pin that this process received. OBS-02 and AVL-04 own the comparison against fleet intent and re-entry verification.
- A custom `admin/settings.hbs` written for the standalone editor can fail to render in managed mode. The managed layout supplies release metadata only, and a template that requires editor data returns a template error.
- The managed settings panel omits the SMTP test button. The authenticated SMTP test route remains available.
- Treat revision pins as sensitive deployment metadata. The pin is the SHA-256 digest of the secret-bearing release bytes described in [decision D5](#decisions). A predictable secret may lose confidentiality if the rest of the release is known. Restrict access to the pin in the environment, startup logs and authenticated admin diagnostics.
- The paths below `/dev/null` are only known to be absent on a Unix.

### Evidence

Integration tests in `tests/managed_startup.rs` (M), unit tests (U), tests with a database in `src/db/tests.rs` (D), which `tools/standalone-baseline/migrations.test.mjs` runs, and two or more servers on PostgreSQL in `tools/fault-environment/cfg-05.test.mjs` (F), which the workflow of the fault environment runs.

| What | Test |
|---|---|
| Two servers that start at once on an empty and on a part-migrated database: each migration runs once, both serve, with the same fingerprint, `/api/config`, sessions and items | F `two servers start at once…` |
| The identity is the first thing asked, and again in each step. One connection at a time until the admission is done. | F the same |
| A server that waits says so at once, and doesn't serve | F `a server waits for the migrations of another…` |
| Another deployment, or none: one connection, one statement, no table | F `a server that isn't for this database…`, D `a_managed_server_is_only_admitted_to_its_deployment` |
| A standby that stays one: as many attempts as for a database that can't be reached, without the lock, a migration or a listener | F `that stays one…` |
| The writer is killed in a migration of one server while another waits for the standby. After its promotion both go on and serve, and each migration is there once. | F `that is promoted…` |
| The database stops being the writer between the two checks, and in a migration | F `a database that stops being the writer…` |
| No reason to try again counts for another | U `setbacks_of_an_admission` |
| A connection that is lost before, in and after a migration, and in the conversions | F `a server that loses its connection…` |
| Only a lost connection is one: errors that say so, and one that is only found at the `COMMIT`, are failures. A standalone server tries none of them again. | D `a_step_that_loses_its_connection` |
| The pool limits libpq and r2d2 to five seconds for a deployment, and keeps less | U `a_failover_is_not_outwaited`, `the_pool_connects_with_the_url_for_libpq`, D `each_new_connection_is_checked` |
| The deployment changes while the server waits for the lock | D `the_deployment_is_checked_with_the_lock` |
| Newer schema, no advisory locks, failed migration | D `a_managed_server_refuses_a_schema_that_it_cannot_serve`, F `a schema that this version can't serve` |
| A failed conversion, which panics in a standalone server | F the same |
| Missing and different signing key, and a pin that differs in one digit. No connection, nothing in an empty database, and no key is created. | F `a signing key that is missing…`, M `a_signing_key_that_the_release_does_not_name`, U `a_managed_server_needs_the_signing_key_of_its_release` |
| Shared setting and `PG*` variable in the environment | M `an_environment_that_is_not_for_a_managed_server`, F `an environment that isn't for this deployment` |
| Values that aren't Unicode, with and without dotenv | M the same, and `dotenv_does_not_replace_what_is_not_unicode` |
| A wrong pin, contract or setting: no connection, and nothing in an empty database | F `a server with the wrong release…`, M `a_release_that_is_not_the_pinned_one` |
| `DATABASE_CONN_INIT` with another `search_path`, on two servers at once: no connection, nothing in either schema | F `two servers refuse statements for each connection`, U `statements_for_each_connection_are_refused` |
| The key that was checked is the one that signs, and its file is read once | F `a signing key that is missing…` |
| The mode from stdin or a FIFO, for a standalone server as before this package | `the_mode_can_come_from_a_pipe` in `tests/provider_startup.rs` |
| The mode with other padding, case, encoding or end of line, from a file and from the variable: the selection and the check for a dotenv error agree | `a_dotenv_error_follows_the_mode_of_the_selection` in `tests/provider_startup.rs` |
| A dotenv file with an error | M `a_malformed_dotenv_file_is_not_shown` |
| Each refusal about the release | M `a_release_that_is_not_the_pinned_one`, U in `src/config/tests/release.rs` |
| The setting is named for each check of `validate_config`, without its value | U `a_refused_configuration_names_the_setting`, M `a_release_whose_settings_are_not_valid` |
| `--version` and `backup` don't connect | M `offline_commands_do_not_connect` |
| Retries | U `attempts_to_reach_the_database`, `a_driver_that_does_not_give_up` |
| `~/.pgpass`, `~/.postgresql/postgresql.crt` and `~/.postgresql/root.crl` are used by libpq for a standalone server, and not for a managed one | U `nothing_comes_from_the_home_directory` |
| Key files that libpq refuses | U `keys_that_others_can_read` |
| The fingerprint changes with the shared policy only | F `the fingerprint is that of the shared policy` |
| No password, role, URL, key or secret of the release in what any of these servers wrote, also at level `trace` with the query logger | F `after`, M in each test |

The last row covers what these tests do: each refusal, the start, the pool as it opens and as it loses its database, and the queries of a registration and a login. It doesn't cover every message that a running server can write. The exception for the dotenv file is under [limits](#limits).

### Mutants

71 faults, each built and run alone. None survived. The 21 about the writer, a lost connection, and the limits and parameters of a connection, which are the last in the table, ran with the code as it is here. The others ran with the code of the time: the six about how the mode is understood right before DB-07 was merged, the 14 about the order of the start, the signing key, both digests and inputs from a pipe right before those six, and the rest before the key was checked ahead of the admission. The second in the table ran again with the code as it is here. The letter says where a test is, as above. Most faults fail other tests too.

| Mutant | Killed by |
|---|---|
| The migrations run before the deployment is verified | D `a_managed_server_is_only_admitted_to_its_deployment`, D `the_deployment_is_checked_with_the_lock`, F `two servers start at once…`, F `a server that isn't for this database…` |
| The deployment is verified outside the lock only | D `the_deployment_is_checked_with_the_lock`, F `two servers start at once…` |
| The pool is opened for another deployment | D `each_new_connection_is_checked`, which was there before |
| The server is admitted before the key is checked | F `a signing key that is missing…`, M `a_signing_key_that_the_release_does_not_name` |
| The key is read again to sign with it | F `a signing key that is missing…` |
| The check for a dotenv error reads the mode from a pipe | `the_mode_can_come_from_a_pipe` in `tests/provider_startup.rs` |
| The check for a dotenv error trims ASCII whitespace only, doesn't trim, ignores the case, takes a file that isn't UTF-8 for standalone, or trims the variable (five faults) | `a_dotenv_error_follows_the_mode_of_the_selection` in `tests/provider_startup.rs` |
| The selection trims ASCII whitespace only, where the check doesn't | `a_dotenv_error_follows_the_mode_of_the_selection` in `tests/provider_startup.rs` |
| A setting from a pipe is accepted | M `an_environment_that_is_not_for_a_managed_server` |
| A file that isn't a key is accepted | M `a_signing_key_that_the_release_does_not_name`, U `a_managed_server_needs_the_signing_key_of_its_release` |
| The release is read after the admission | M `a_release_that_is_not_the_pinned_one`, M `a_release_whose_settings_are_not_valid`, F `a server with the wrong release…` |
| `DATABASE_CONN_INIT` is accepted | U `statements_for_each_connection_are_refused`, M `a_release_whose_settings_are_not_valid`, F `two servers refuse statements for each connection` |
| The refusal shows `DATABASE_CONN_INIT` | U `statements_for_each_connection_are_refused`, M `a_release_whose_settings_are_not_valid` |
| The text of the driver is on stderr | D `a_managed_server_is_only_admitted_to_its_deployment`, D `a_managed_server_refuses_a_schema_that_it_cannot_serve`, F `a schema that this version can't serve` |
| `--version` connects | M `offline_commands_do_not_connect` |
| `backup` connects | M `offline_commands_do_not_connect` |
| `--version` validates the configuration | M `offline_commands_do_not_connect` |
| The panic of a conversion shows its text | F `a schema that this version can't serve` |
| Unknown migrations only warn | D `a_managed_server_refuses_a_schema_that_it_cannot_serve`, F `a schema that this version can't serve` |
| Waiting for the lock counts as a failed attempt | D `the_deployment_is_checked_with_the_lock`, F `two servers start at once…`, F `a server waits for the migrations of another…` |
| A wait isn't reported at once | F `a server waits for the migrations of another…` |
| One attempt too many | U `attempts_to_reach_the_database` |
| An attempt that timed out isn't waited for | U `a_driver_that_does_not_give_up` |
| An attempt that is still under way is tried again | U `a_driver_that_does_not_give_up` |
| The password file, the client certificate or the revocation list comes from the home directory (three) | U `nothing_comes_from_the_home_directory` |
| The permissions of the key file aren't checked | U `keys_that_others_can_read` |
| A missing signing key is created | U `a_managed_server_needs_the_signing_key_of_its_release` |
| Another signing key is accepted | U `a_managed_server_needs_the_signing_key_of_its_release` |
| Only the first 12 digits of the key's digest count | U `a_managed_server_needs_the_signing_key_of_its_release`, F `a signing key that is missing…` |
| Only the first 12 digits of the revision count | U `revision_requires_all_lowercase_hex_digits_to_match`, F `a server with the wrong release…` |
| The signing key isn't checked at the start | F `a signing key that is missing…` |
| `PG*` variables are ignored | M `an_environment_that_is_not_for_a_managed_server` |
| `_FILE` of a Shared setting is ignored | M `an_environment_that_is_not_for_a_managed_server` |
| Values that aren't Unicode are looked for after dotenv, or ignored (two) | M `dotenv_does_not_replace_what_is_not_unicode` |
| The line that dotenv can't parse is shown, always or if only the file has the mode (two) | M `a_malformed_dotenv_file_is_not_shown` |
| A NUL byte in the dotenv file isn't looked for | M `a_malformed_dotenv_file_is_not_shown` |
| The refusal has the value of the setting | U `a_refused_configuration_names_the_setting` |
| `log_level` isn't validated | U `a_refused_configuration_names_the_setting` |
| No warning about `client_kdf_iter` | M `a_release_whose_settings_are_not_valid` |
| The pool has no query logger | F `nothing secret is logged at any level` |
| The line with the report isn't logged | F `two servers start at once…`, F `the fingerprint is that of the shared policy` |
| `Config::database_url` has another text | M `offline_commands_do_not_connect` |
| A database that isn't the writer counts as one that can't be reached, or as a failed migration (two) | D `a_managed_server_is_only_admitted_to_its_deployment`, F `that stays one…`, F `that is promoted…`, F `a database that stops being the writer…` |
| The wait for the writer has no limit, as that for the lock | F `that stays one…` |
| The wait for the writer has one round too many or never ends, or both reasons share one count (three) | U `setbacks_of_an_admission` |
| The wait for the writer isn't reported, or each time (two) | F `that stays one…` |
| The writer isn't checked before the lock is asked for | F `that stays one…` |
| The writer isn't checked with the lock | F `a database that stops being the writer…` |
| A lost connection fails the migration: always, if it was lost in the step, or if that was while the step was stored (three) | D `a_step_that_loses_its_connection`, F `a server that loses its connection…` |
| A standalone server tries again too | D `a_lost_connection_releases_the_lock`, D `a_step_that_loses_its_connection` |
| Each failed step is tried again | D `a_step_that_loses_its_connection`, D `a_managed_server_refuses_a_schema_that_it_cannot_serve` |
| The pool waits longer than five seconds for a connection, in libpq or in r2d2 (two) | U `a_failover_is_not_outwaited` |
| The limit of five seconds extends a shorter one, in libpq or in r2d2 (two) | U `the_pool_connects_with_the_url_for_libpq`, D `each_new_connection_is_checked` |
| A `connect_timeout` in the URL drops the TCP defaults, or lets the certificate come from the home directory (two) | U `url_for_libpq` |
