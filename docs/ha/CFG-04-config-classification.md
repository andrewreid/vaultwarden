# CFG-04 · Configuration field classification

Every field in `make_config!` declares a scope, sensitivity, refresh method and consistency requirement. The declaration produces [`FIELD_METADATA`](../../src/config.rs#L162) at compile time. The [schema tests](../../src/config/tests/classification.rs) check combinations, pin security invariants and the set of locally overridable keys, and compare the complete [classification golden](../../src/config/tests/classification.tsv). [Configuration workstream](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration#cfg-04-classify-every-configuration-field)

## Scope

| Class | Authority |
| --- | --- |
| Bootstrap | An input available before opening the policy store. The bootstrap loader owns it. A locator can differ by site if it resolves to the same verified authority where required. |
| Shared | The deployment release or shared store supplies one effective value. Managed replicas resolve a common value or approved secret reference and version. Local environment is ineligible as a fallback for this scope. |
| Site | An input that may be set for a site. It may affect how the application reaches a service within the constraints of the deployment policy. |
| Replica | An input used to tune a specific process or host. It may vary among replicas, subject to ordinary value validation and any separate fleet invariants such as job eligibility. |

The table covers the macro fields, including generated fields, deprecated aliases and the test-only KDF setting.
`ENV_FILE`, `CONFIG_FILE`, provider inputs and Rocket's own inputs are read outside the macro. The provider startup guard
already owns the existing `VW_PROVIDER_*` and `VW_HA_*` names. `CONFIG_FILE`, `ENV_FILE` and the provider, identity and
trust inputs are bootstrap concerns. Rocket captures its Figment configuration at startup. Address, port and workers are replica concerns. TLS settings
and forwarded headers must preserve the canonical ingress origin, and private TLS keys need secret treatment.
`HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` are per-process outbound proxy inputs outside the macro. They may contain
credentials. When the proxy resolves the destination, standalone skips its non-global address check on the resolved
destination. CFG-05 needs to control those inputs as part of outbound policy. [Provider guard](../../src/provider.rs#L24) ·
[Rocket Figment](../../src/main.rs#L547) · [NET-01](NET-01-client-proxy-requirements.md#ingress-contract) ·
[Proxy behavior](../../src/config.rs#L734)

## Secret handling

| Class | Managed handling |
| --- | --- |
| Public | Ordinary configuration data. The setting is intended to carry no credential or private identity data. |
| Secret | A credential or an input designed to accept one inline. Handle by reference or approved bootstrap input such as a mounted file. Exclude clear values from admin rendering and payloads, logs, exports, errors, and support bundles. Compare approved versions or identity proofs across replicas. |
| DerivedSensitive | Data such as internal endpoints, lists of addresses and values derived from sensitive inputs. Mask in diagnostics and support output. Keep the original input or its derived value out of public exports. |

The same field declaration carries the **legacy display** projection. It replaces the old `Pass` string alias and
support-mask name list. `Password` keeps the admin password control and uses `***` for a present value in support JSON.
An unset optional password stays null. `PrivacyMask` keeps the existing punctuation-preserving support mask and form
type. `Plain` keeps the existing standalone projection. Managed data needs its own projection.

When an object-store URI contains inline credentials, standalone support output shows `data_folder`,
`icon_cache_folder`, `attachments_folder`, `sends_folder` and `rsa_key_filename` in full. The defaults for
`tmp_folder` and `templates_folder` can inherit the same credentials verbatim and are shown in full as well.
The schema names these seven `Secret` fields as legacy `Plain` exceptions. CFG-08/09 own redaction before managed
administration or export. Reporting the standalone exposure upstream needs an owner decision.

The credential-bearing `database_url` retains the legacy character mask in support and the password control
chosen by the admin template. The standalone settings payload and HTML still carry the original admin inputs and
defaults, including password fields. Legacy JSON serializes saved values as supplied. Some bootstrap errors and
storage logs include paths. The named `DerivedSensitive` exceptions with legacy `Plain` output are
`database_conn_init`, `ip_header_trusted_proxies`, `http_request_block_regex`, `icon_blacklist_regex`,
`sso_authorize_extra_params` and `sso_audience_trusted`. They can reveal internal networks, host names, authorization
or client identifiers, or sensitive SQL literals. [S3 credentials](../../src/storage.rs#L215) ·
[Admin JSON](../../src/config.rs#L404) · [Admin controls](../../src/static/templates/admin/settings.hbs#L24) ·
[Startup storage checks](../../src/main.rs#L436)

## Refresh method

| Class | Meaning |
| --- | --- |
| Live | A consumer gets the new value on the next snapshot read. Existing requests, issued credentials, scheduled work already running, and client caches can finish under the values they already used. Admin editability is a separate property. |
| Restart | Launch-time behavior, process identity or multiple retained consumers must be recreated together. Restart the process for complete effect today. |
| Reinitialize(component) | Recreate or invalidate the named component for complete effect. Except for existing expiry or per-render paths noted below, standalone has no settings-change hook for these components. Restart recreates them today. |
| FirstStartOnly | A deployment invariant established once, which cannot be changed by a policy update or a regular restart. No current macro field uses this class. For example, the key locator can be changed during a coordinated restart even though a deployment must verify the intended key. |

The classification uses the strongest refresh requirement among the consumers of each field, including debug-only
routes. A `Live` setting can still be read-only in the admin UI. Changing the original environment or an on-disk
file outside of the settings API takes a restart because there is no polling of those inputs.

## Consistency and age

- **MustAgree** covers restrictions, security decisions, authoritative namespace and identity, and schedule activation.
  Every admitted replica and worker must use the active value. Drain or fence old consumers before activation.
  For `database_url`, agreement is on the verified database deployment and authority. For `data_folder`,
  agreement is on the resolved authority for its derived database, signing key and file namespaces.
- **ShouldAgree** covers shared behavior without an independent security or schedule restriction. It uses the same
  shared revision and admission checks as `MustAgree`. A compatible managed rollout may overlap only under A5's
  conditions. This class grants no extra time on old distributed policy.
- **Free** permits different local values. There is no independent per-field freshness check for local tuning. The
  replica stays subject to the deployment's admission fence.

For REL-04, FND-02 A1 proposes a 120-second limit since last successful verification of the active revision, pending
the C3 ruling. The cutoff is the earlier of that limit and original expiry. It applies only while the A3 activation
guarantee still holds. A superseded policy or unprovable activation fences earlier. A4 keeps age and expiry across a
restart and A7 requires verification on re-entry. A1 supplies no grace for serving superseded restrictions. Managed
REL-01 uses A5 release compatibility, with zero overlap for conflicting restrictions. [FND-01](FND-01-failure-contracts.md#fences-and-recovery) ·
[FND-02 A1–A7](FND-02-service-objectives.md#policy-and-configuration-age) ·
[AVL-01 evidence and policy age](AVL-01-operation-matrix.md#evidence-supplied-to-policy)

## Standalone precedence and managed override admission

CFG-01 and the merged CFG-02/03 behavior load dotenv without replacing keys already in the process environment.
A variable and its `_FILE` form are mutually exclusive. The latter reads and trims a file. The environment-derived
`CONFIG_FILE` or `DATA_FOLDER/config.json` locates the saved file. The builder applies every present saved JSON
field **over** the environment. Fields absent or null fall back to the environment and then the defaults or derived
values. The startup environment stays captured. An admin save replaces the saved overrides after dropping
read-only fields. Save and reset store the change, activate a snapshot, then invalidate rendered CSS. A load error
uses environment and defaults with the existing diagnostic. [CFG-01 input tests](../../src/config/tests.rs#L165) ·
[`_FILE` inputs](../../src/util.rs#L466) · [CFG-02](CFG-02-config-store.md) · [CFG-03](CFG-03-config-manager.md)

The managed model has independent bootstrap inputs, trusted shared fields, then a site or replica input map.
[`apply_site_overrides`](../../src/config/schema.rs) checks canonical JSON property names and returns the merged object
only if all keys are allowed. It rejects unknown names, environment spellings including uppercase and `_FILE` keys,
non-local scopes and every `MustAgree` field, including values equal to the shared value or null. Errors carry only
a constant reason or a schema-owned key. Apply it before deserializing into `ConfigBuilder`, since the standalone
parser ignores unknown properties.

The helper accepts both local scopes without knowing the origin of the override map. It passes through the shared
base as supplied, including any unknown or bootstrap keys. CFG-05 needs to check the override source's specific
scope and validate the shared keys before the merge. For the three locally overridable, admin-editable fields
(`icon_download_timeout`, `log_timestamp_format` and `dns_prefer_ipv6`), a shared value acts as a fleet default.
The two icon cache lifetimes are shared settings. A null override on an eligible field discards the supplied base
value, so builder resolution falls through to the eligible environment input or its default.

Using a local environment builder underneath an incomplete shared JSON map would let **every Shared field in the
table below** leak in from its environment spelling when missing or null. Every Shared `MustAgree` row is a
restriction, trust, authority or schedule risk, including deprecated icon and SMTP flags that remain effective when
their replacements are omitted. The computed exceptions whose direct inputs are ignored are `domain_set`,
`_ip_header_enabled`, `_icon_service_url`, `_icon_service_csp`, `_max_note_size`, `sso_callback_path` and
`_smtp_img_src`. Their controlling inputs are also listed. `domain_origin` and `domain_path` are auto-defaulted and
can be supplied directly today. The test-only `client_kdf_iter` is honored only under `unsafe_test_mode`. A
bootstrap `DATA_FOLDER` also supplies defaults for the database, replica paths, file namespaces and signing key.
Resolve and verify any shared bindings derived from it against the trusted deployment. For `DATABASE_URL` the
risk of a naive mapping is a process connecting to a different authority even though it has matching policy fields.
[Builder merge and normalization](../../src/config.rs#L320) · [DB-02 deployment verification](DB-02-database-bootstrap.md#identity-of-a-deployment)

## Captured settings

The inventory covers settings that determine initialization or are retained past the next snapshot read. It
includes startup, lazy first use and time-limited component caches. The underlying file or credential can also
have a longer lifecycle than the setting that locates it.

| Fields | Capture and retained effect | Refresh |
| --- | --- | --- |
| `data_folder` | `Config::load` derives the saved file locator from the environment. `JsonFileConfigStore` retains path, parent and name. Startup checks the effective folder and the builder uses it for dependent defaults. [src/config.rs:1568](../../src/config.rs#L1568) · [src/config/store.rs:25](../../src/config/store.rs#L25) · [src/main.rs:436](../../src/main.rs#L436) | Restart |
| `database_url`, `enable_db_wal`, `db_connection_retries` | Bootstrap retains the URL in the connection manager and latches `ACTIVE_DB_TYPE`. SQLite WAL is applied at migration setup. The standalone retry loop takes its attempt budget once. Managed startup reads its retry budget before shared policy. [src/db/mod.rs:187](../../src/db/mod.rs#L187) · [src/db/mod.rs:207](../../src/db/mod.rs#L207) · [src/main.rs:537](../../src/main.rs#L537) · [FND-05 bootstrap inputs](FND-05-provider-rules.md#bootstrap-inputs) | Restart |
| `database_timeout` | FND-05 assigns this input to the managed bootstrap connection attempt. The later application pool captures it as its connection timeout. Checkout also reads the current value when acquiring the semaphore and calling `get_timeout`. [FND-05 bootstrap inputs](FND-05-provider-rules.md#bootstrap-inputs) · [src/db/mod.rs:209](../../src/db/mod.rs#L209) · [src/db/mod.rs:233](../../src/db/mod.rs#L233) | Restart |
| `database_max_conns`, `database_min_conns`, `database_idle_timeout`, `database_conn_init` | The pool builder and semaphore retain capacity and idle timeout. `DbConnOptions` retains initialization SQL for every connection, including new connections in an existing pool. [src/db/mod.rs:209](../../src/db/mod.rs#L209) · [src/db/mod.rs:314](../../src/db/mod.rs#L314) | Reinitialize(DatabasePool) |
| `rsa_key_filename` | Startup reads or creates the PEM and sets the process's private, public and derived prelogin key cells once. [src/main.rs:84](../../src/main.rs#L84) · [src/auth.rs:72](../../src/auth.rs#L72) · [src/auth.rs:79](../../src/auth.rs#L79) · [src/auth.rs:101](../../src/auth.rs#L101) | Restart |
| `domain`, `domain_origin`, `domain_path` | Rocket retains mounted paths and `BetterLogging` retains the prefix. JWT issuers keep first-use settings. The WebAuthn MFA static retains the relying-party ID, origin and name, with a fixed timeout. Its user verification preference is read per call. The generated callback also flows into the OIDC client cache. Live CORS, links and path reads may already reflect an edit. [src/main.rs:547](../../src/main.rs#L547) · [src/main.rs:576](../../src/main.rs#L576) · [src/util.rs:318](../../src/util.rs#L318) · [src/auth.rs:55](../../src/auth.rs#L55) · [src/auth/two_factor.rs:12](../../src/auth/two_factor.rs#L12) · [src/sso.rs:21](../../src/sso.rs#L21) · [src/api/core/two_factor/webauthn.rs:41](../../src/api/core/two_factor/webauthn.rs#L41) | Restart |
| `tmp_folder` | Startup creates the directory. Rocket retains the canonicalized path in its configuration. [src/main.rs:90](../../src/main.rs#L90) · [src/main.rs:557](../../src/main.rs#L557) | Restart |
| `templates_folder` | `Config` retains a Handlebars registry created at load. Development reload reads the current folder for a render but fallback rendering always uses the original registry. [src/config.rs:1576](../../src/config.rs#L1576) · [src/config.rs:1694](../../src/config.rs#L1694) | Reinitialize(Templates) |
| `web_vault_enabled`, `web_vault_folder`, `reload_templates` | Startup checks the configured vault assets. Rocket retains routes and catchers, including the debug-only static override route selected by `reload_templates`. The folder's web release is also latched on first use of the version helper. File requests and template rendering still read their current settings. [src/main.rs:519](../../src/main.rs#L519) · [src/api/web.rs:29](../../src/api/web.rs#L29) · [src/util.rs:659](../../src/util.rs#L659) · [src/config.rs:1870](../../src/config.rs#L1870) | Restart |
| `admin_token`, `disable_admin_token` | Admin route and catcher sets retain token presence and bypass status from startup. Mounted login checks the token value live. Existing admin cookies live out their issued lifetime. [src/api/admin.rs:41](../../src/api/admin.rs#L41) · [src/api/admin.rs:77](../../src/api/admin.rs#L77) · [src/api/admin.rs:233](../../src/api/admin.rs#L233) · [src/main.rs:579](../../src/main.rs#L579) | Restart |
| `enable_websocket`, `push_enabled` | Rocket mounts the WebSocket routes conditionally. `NOTIFICATIONS_DISABLED` latches both switches on first use. Subsequent sends also use live gates. [src/api/notifications.rs:139](../../src/api/notifications.rs#L139) · [src/api/notifications.rs:390](../../src/api/notifications.rs#L390) | Restart |
| `push_installation_id`, `push_installation_key`, `push_identity_uri` | The relay token derived from these settings is held until its expiry. Registration uses the current installation ID and relay requests look up the relay URI. [src/api/push.rs:36](../../src/api/push.rs#L36) · [src/api/push.rs:51](../../src/api/push.rs#L51) · [src/api/push.rs:76](../../src/api/push.rs#L76) · [src/api/push.rs:113](../../src/api/push.rs#L113) | Reinitialize(PushToken) |
| `job_poll_interval_ms` | Zero suppresses scheduler creation at startup. The running thread reads the interval again for each sleep. A change to or from zero does not stop or create the thread. [src/jobs.rs:26](../../src/jobs.rs#L26) · [src/jobs.rs:335](../../src/jobs.rs#L335) | Reinitialize(Scheduler) |
| `send_purge_schedule`, `trash_purge_schedule`, `incomplete_2fa_schedule`, `emergency_request_timeout_schedule`, `emergency_notification_reminder_schedule`, `event_cleanup_schedule`, `auth_request_purge_schedule`, `duo_context_purge_schedule`, `purge_incomplete_sso_auth`, `purge_sends_otp`, `_enable_duo`, `org_events_enabled`, `events_days_retain` | The scheduler captures parsed cron expressions and the registered job set when its thread starts. Duo and audit settings gate registration, even though request or job code also reads them live. [src/jobs.rs:69](../../src/jobs.rs#L69) · [src/jobs.rs:78](../../src/jobs.rs#L78) · [src/jobs.rs:281](../../src/jobs.rs#L281) · [src/jobs.rs:351](../../src/jobs.rs#L351) | Reinitialize(Scheduler) |
| `icon_service`, `_icon_service_url`, `_icon_service_csp` | Rocket selects internal vs. external routes once. The generated redirect and CSP values are read live but must agree with that route selection. [src/api/icons.rs:31](../../src/api/icons.rs#L31) · [src/api/icons.rs:98](../../src/api/icons.rs#L98) · [src/util.rs:124](../../src/util.rs#L124) | Restart |
| `icon_download_timeout` | A process-wide lazy HTTP client retains its timeout. [src/api/icons.rs:39](../../src/api/icons.rs#L39) · [src/api/icons.rs:69](../../src/api/icons.rs#L69) | Reinitialize(IconClient) |
| `log_level` | The logger captures default and module filters, including SMTP and DB query overrides. The level also sets Rocket's `BetterLogging` flags and whether startup installs DB instrumentation. [src/main.rs:230](../../src/main.rs#L230) · [src/main.rs:340](../../src/main.rs#L340) · [src/main.rs:97](../../src/main.rs#L97) · [src/util.rs:318](../../src/util.rs#L318) · [src/db/mod.rs:191](../../src/db/mod.rs#L191) | Restart |
| `smtp_debug`, `extended_logging`, `log_file`, `use_syslog` | Logger setup builds SMTP filters, formatting and output sinks before applying the global dispatch. The extended formatter reads `log_timestamp_format` on every record. [src/main.rs:283](../../src/main.rs#L283) · [src/main.rs:346](../../src/main.rs#L346) · [src/main.rs:360](../../src/main.rs#L360) · [src/main.rs:379](../../src/main.rs#L379) | Reinitialize(Logger) |
| `login_ratelimit_seconds`, `login_ratelimit_max_burst`, `unauthenticated_ratelimit_seconds`, `unauthenticated_ratelimit_max_burst`, `admin_ratelimit_seconds`, `admin_ratelimit_max_burst` | The three process-local limiter statics retain refill periods and burst quotas from first use. [src/ratelimit.rs:14](../../src/ratelimit.rs#L14) | Reinitialize(RateLimiters) |
| `sso_client_id`, `sso_client_secret`, `sso_authority`, `sso_callback_path` | OIDC discovery and `CoreClient` retain the registration, trusted metadata and redirect URI under one cache key when caching is enabled. Entries can expire. The refresh result cache also retains exchanges for 30 seconds independently of discovery caching. [src/sso_client.rs:30](../../src/sso_client.rs#L30) · [src/sso_client.rs:123](../../src/sso_client.rs#L123) · [src/sso_client.rs:178](../../src/sso_client.rs#L178) · [src/sso_client.rs:189](../../src/sso_client.rs#L189) · [src/sso_client.rs:361](../../src/sso_client.rs#L361) | Reinitialize(OidcClient) |
| `sso_client_cache_expiration` | The cache's TTL is set once. The setting controls cache lookup live, so zero bypasses it without changing the stored TTL or clearing old entries. [src/sso_client.rs:30](../../src/sso_client.rs#L30) · [src/sso_client.rs:190](../../src/sso_client.rs#L190) | Reinitialize(OidcCache) |

Other retained resources either read the next snapshot value or have separate input ownership:

- The rendered web CSS cache holds feature-dependent output, including signups, SSO, Sends and MFA. Successful save
  and reset invalidate it. CFG-08 must invalidate rendered CSS on every managed activation. Individual refresh
  classifications do not encode that dependency. [src/api/web.rs:76](../../src/api/web.rs#L76) · [src/api/web.rs:92](../../src/api/web.rs#L92) ·
  [src/config.rs:1582](../../src/config.rs#L1582) · [src/config.rs:1658](../../src/config.rs#L1658)
- OpenDAL retains operators by path. A changed attachment, Send or icon-cache path is looked up by its new key.
  The S3 credential provider chain is initialized once from AWS SDK inputs, which are outside the macro. Embedded URI
  options belong to the operator cache key. [src/storage.rs:53](../../src/storage.rs#L53) ·
  [src/storage.rs:181](../../src/storage.rs#L181) · [src/config.rs:1682](../../src/config.rs#L1682)
- Shared HTTP clients retain resolvers and connection pools. DNS preference and outbound block checks are read per
  applicable resolution, redirect and request. The regex cache compares the input before reuse. HTTP connections
  already open can keep their resolved peer. [src/http_client.rs:22](../../src/http_client.rs#L22) ·
  [src/http_client.rs:65](../../src/http_client.rs#L65) · [src/http_client.rs:81](../../src/http_client.rs#L81) ·
  [src/http_client.rs:331](../../src/http_client.rs#L331)
- SMTP and Sendmail transports are built for a send. Their connection settings are live. SMTP logging has a separate
  capture above. Rate limiter counters, socket maps and issued JWTs retain operational state, while their relevant
  configuration is accounted for at the capture or issuance sites. [src/mail.rs:25](../../src/mail.rs#L25) ·
  [src/mail.rs:695](../../src/mail.rs#L695) · [IAM-01](IAM-01-authentication-state.md#tokens)

### Admin findings for CFG-08 and CFG-09

| Editable setting | What the current save can leave behind |
| --- | --- |
| `domain` | The old mount prefix, cached JWT issuers, WebAuthn MFA relying party and possibly cached SSO callback remain. Reads that are live can switch immediately. |
| `admin_token` | Present-to-present rotation changes the login comparison. Changing presence leaves the startup route and catcher choices in place. Previously issued admin sessions remain valid under their existing lifetime. |
| `reload_templates` | Per-render changes take effect immediately. A build with debug assertions keeps the original static override route decision. |
| `icon_download_timeout` | The lazy HTTP client keeps the old timeout until restart. A save before first use can affect its initial construction. |
| `sso_client_id`, `sso_client_secret`, `sso_authority` | Discovery may keep the old client until invalidation or expiry. The separate refresh-result cache can reuse an earlier exchange. |
| `sso_callback_path` | The form lists it as editable, but the builder always computes it from `domain`. A domain change can leave the former callback in cached clients. |
| `sso_client_cache_expiration` | Bypassing the cache is live. Once the cache exists, a different nonzero TTL requires recreating it. |
| `_enable_duo` | MFA availability changes live. Context cleanup remains scheduled or absent according to the startup setting. |

A save can also drop read-only values originally supplied by handwritten JSON, so the active snapshot can diverge
from already initialized consumers even without an editable field in the same component. CFG-08 and CFG-09 need to
use the refresh metadata for all changed effective values, including regenerated defaults. [Admin read-only behavior](../../src/config/tests/admin.rs) ·
[CFG-03 cache and snapshot behavior](CFG-03-config-manager.md#snapshots)

## Cross-check against the HA decisions

- **Policy and age.** FND-01, FND-02 and AVL-01 require one current authority, no fallback to a weaker authentication
  path, and fencing at supersession or expiry. The classes above enforce shared authority for native and SSO login,
  MFA, admin, organization restrictions, CSP, signup and schedules. AVL-01's standalone control row and the wiki
  architecture still describe activation before a failed save. CFG-03 superseded that observation with store-before-activate.
  [AVL-01 standalone behavior](AVL-01-operation-matrix.md#standalone-control-and-gaps) ·
  [CFG-03 failed changes](CFG-03-config-manager.md#failed-and-concurrent-changes)
- **Authentication and ingress.** IAM-01 and NET-01 tie the origin and PEM to issued tokens, prelogin, MFA and passkeys.
  They tie forwarded IP handling to request approval and rate limits. Identical limiter settings do not aggregate
  per-process budgets. Trusted ranges might eventually be a qualified site binding, as the wiki describes. The present
  header and trust inputs can change the address evidence by themselves, so the generic override rule rejects them.
  [IAM-01](IAM-01-authentication-state.md) · [NET-01](NET-01-client-proxy-requirements.md) ·
  [Architecture scopes](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#scope-and-activation)
- **Jobs.** JOB-02 retains one configured schedule per job and allows `JOB_POLL_INTERVAL_MS=0` on other replicas.
  The configuration help describes zero as globally disabling jobs. In a multi-replica deployment it disables only
  that process at startup. The deployment must still arrange eligible workers. The interval is a local setting and the
  cron inputs and eligibility predicates for individual jobs are shared. [JOB-02](JOB-02-job-store.md#the-contract)
- **Notifications.** BUS-02 permits moving the publication gate or requiring uniform `ENABLE_WEBSOCKET`. Today
  disabling it on one origin suppresses publication on that origin, so it must be uniform. [BUS-02 follow-ups](BUS-02-notification-bus.md#follow-up-work)
- **Database.** FND-05 and DB-02 describe a pre-policy connection with verified deployment identity and a pool opened
  after policy is available. The bootstrap locator and later pool settings have separate authority and refresh needs.
  A different local database proxy can be allowed when it reaches the same verified authority. [FND-05](FND-05-provider-rules.md#boundaries-and-defaults) ·
  [DB-02](DB-02-database-bootstrap.md#steps)

## Needs owner ruling

The following recommendations are **proposed**, pending owner approval. The schema currently permits only
`Free` consistency for `Site` and `Replica`. Before permitting site-specific values that require verification,
CFG-05 needs a way to express and enforce that verification requirement for bindings such as ingress trust ranges
and file gateways.

| Fields | Proposed ruling | Consequence |
| --- | --- | --- |
| `ip_header`, `ip_header_trusted_proxies`, `_ip_header_enabled` | Keep Shared, MustAgree. Permit site-specific trusted ranges only after verification exists. | Site ingress choices must preserve anti-spoofing, approval address checks and rate limits. |
| `attachments_folder`, `sends_folder` | Keep Shared, MustAgree until CFG-05 can verify file namespaces. | A site endpoint can vary only if it resolves to the intended namespace. |
| `icon_cache_folder` | Keep Shared, MustAgree with the current path grammar. A replica-local binding could be limited to local disk. | An unrestricted override can redirect requests to object storage and disclose requested icon names. |
| `rsa_key_filename` | Keep Shared, MustAgree and compare the loaded signing identity independently of the path. | Paths alone cannot prove that replicas loaded the same signing key. |
| `web_vault_folder`, `templates_folder` | Keep Shared, MustAgree. | Replicas serve the intended web release and trusted admin and mail templates. |
| `sendmail_command` | Keep Shared, MustAgree. | A different mail helper could receive account or verification messages. |
| `log_level` | Keep Shared, MustAgree and consider a later bounded local logging control. | The current syntax can enable sensitive SMTP and SQL instrumentation. This exception to FND-05's designation of logging as replica-local needs owner approval. [FND-05 scope](FND-05-provider-rules.md#bootstrap-inputs) |

## Field inventory

The table is grouped by authority. The golden additionally records the legacy display and admin editability for
every field in declaration order.
### Bootstrap

| Field | Sensitivity | Refresh | Consistency | Reason |
| --- | --- | --- | --- | --- |
| `data_folder` | Secret | Restart | MustAgree | Locates the JSON store and supplies the default database, signing key and vault file locations. Agreement is on their resolved authorities. |
| `database_url` | Secret | Restart | MustAgree | Locates the verified database authority for bootstrap and has credentials. Different site URLs can reach the same deployment. |
| `db_connection_retries` | Public | Restart | Free | Sets the attempt budget on the startup connection loop. Managed startup reads it before shared policy. |
| `database_timeout` | Public | Restart | Free | Sets the managed bootstrap connection-attempt timeout and the later pool timeout. Checkout also reads it. |

### Shared

| Field | Sensitivity | Refresh | Consistency | Reason |
| --- | --- | --- | --- | --- |
| `icon_cache_folder` | Secret | Live | MustAgree | The cache can disclose requested domains to a configured S3 endpoint. Its URI can carry credentials. |
| `attachments_folder` | Secret | Live | MustAgree | Resolves authoritative attachment bytes. An S3 URI can carry credentials. |
| `sends_folder` | Secret | Live | MustAgree | Resolves authoritative file Send bytes. An S3 URI can carry credentials. |
| `templates_folder` | Secret | Reinitialize(Templates) | MustAgree | Selects trusted mail and admin templates. Its default can inherit S3 URI options. |
| `rsa_key_filename` | Secret | Restart | MustAgree | Selects the key for signing, verification and prelogin. An S3 URI can carry credentials. |
| `web_vault_folder` | Public | Restart | MustAgree | Selects the browser code executing at the vault origin and the reported web release. |
| `enable_websocket` | Public | Restart | MustAgree | Selects socket routes and gates origin publication, including notifications peers would receive. |
| `push_enabled` | Public | Restart | MustAgree | Selects mobile delivery and contributes to the process-wide notification gate. |
| `push_relay_uri` | Public | Live | MustAgree | Chooses the destination that receives push bearer tokens and device identifiers. |
| `push_identity_uri` | Public | Reinitialize(PushToken) | MustAgree | Chooses the token issuer that receives the installation credential. |
| `push_installation_id` | Secret | Reinitialize(PushToken) | MustAgree | Selects the authenticated relay installation and contributes to a cached token. |
| `push_installation_key` | Secret | Reinitialize(PushToken) | MustAgree | Authenticates the deployment to the relay and contributes to a cached token. |
| `send_purge_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when expired Sends are purged, or disables the job. |
| `trash_purge_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when trashed ciphers become eligible for deletion, or disables the job. |
| `incomplete_2fa_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when possible password compromises trigger mail, or disables the job. |
| `emergency_notification_reminder_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when grantors are warned about pending emergency access. |
| `emergency_request_timeout_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when timed-out emergency access is granted. |
| `event_cleanup_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines when shared audit records are pruned. |
| `auth_request_purge_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines cleanup of shared device approval state. |
| `duo_context_purge_schedule` | Public | Reinitialize(Scheduler) | MustAgree | Determines cleanup of shared Duo authentication contexts. |
| `purge_incomplete_sso_auth` | Public | Reinitialize(Scheduler) | MustAgree | Determines cleanup of shared incomplete SSO exchanges. |
| `purge_sends_otp` | Public | Reinitialize(Scheduler) | MustAgree | Determines cleanup of stored Send verification codes. |
| `domain` | DerivedSensitive | Restart | MustAgree | Defines the service origin, route prefix, passkey relying party and callback URLs. |
| `domain_set` | Public | Live | MustAgree | Derived from explicit domain presence. Selects configured host versus request-derived host. |
| `domain_origin` | DerivedSensitive | Restart | MustAgree | Sets accepted origins and WebAuthn and JWT identity. |
| `domain_path` | DerivedSensitive | Restart | MustAgree | Mounts the server under one external prefix and feeds paths and logging. |
| `web_vault_enabled` | Public | Restart | MustAgree | Selects whether to mount web vault routes and check its assets. |
| `sends_allowed` | Public | Live | MustAgree | Controls whether users may create Sends. |
| `fill_assist_rules_url` | Public | Live | MustAgree | Selects the trusted rules feed used by clients for browser credential filling. |
| `hibp_api_key` | Secret | Live | ShouldAgree | Authorizes breach lookups with the deployment's API account. |
| `user_attachment_limit` | Public | Live | MustAgree | Enforces the per-user attachment quota on any upload replica. |
| `org_attachment_limit` | Public | Live | MustAgree | Enforces the organization attachment quota on any upload replica. |
| `user_send_limit` | Public | Live | MustAgree | Enforces the per-user file Send quota on any upload replica. |
| `trash_auto_delete_days` | Public | Live | MustAgree | Implements retention before irreversible deletion. Purge reads it each run. |
| `incomplete_2fa_time_limit` | Public | Live | MustAgree | Enables and times suspected incomplete-login notifications. |
| `disable_icon_download` | Public | Live | MustAgree | Controls whether an icon request discloses a vault-item hostname upstream. |
| `signups_allowed` | Public | Live | MustAgree | Controls native account admission. |
| `signups_verify` | Public | Live | MustAgree | Requires proof of email ownership. |
| `signups_verify_resend_time` | Public | Live | MustAgree | Throttles signup-verification messages used by the login flow. |
| `signups_verify_resend_limit` | Public | Live | MustAgree | Limits repeated verification messages on failed login. |
| `signups_domains_whitelist` | DerivedSensitive | Live | MustAgree | Restricts native and SSO signup by private email domains. |
| `org_events_enabled` | Public | Reinitialize(Scheduler) | MustAgree | Controls audit recording and whether the scheduler registers audit cleanup. |
| `org_creation_users` | DerivedSensitive | Live | MustAgree | Limits organization creation using an email allowlist. |
| `invitations_allowed` | Public | Live | MustAgree | Controls whether organization admins can admit invitees. |
| `invitation_expiration_hours` | Public | Live | MustAgree | Sets validity for invitations and account verification and deletion links. |
| `emergency_access_allowed` | Public | Live | MustAgree | Enables a path that grants another user access to vault data. |
| `email_change_allowed` | Public | Live | MustAgree | Controls whether a user can change their registered identity address. |
| `password_iterations` | Public | Live | MustAgree | Controls server-side credential hashing and upgrade at login. |
| `password_hints_allowed` | Public | Live | MustAgree | Controls whether potentially sensitive password hints may be set or retrieved. |
| `show_password_hint` | Public | Live | MustAgree | Permits unauthenticated disclosure of hints when mail is unavailable. |
| `admin_token` | Secret | Restart | MustAgree | Authenticates admin login and determines whether protected admin routes exist. |
| `invitation_org_name` | Public | Live | ShouldAgree | Keeps deployment invitation branding consistent. |
| `events_days_retain` | Public | Reinitialize(Scheduler) | MustAgree | Sets audit retention and determines whether cleanup is registered at all. |
| `client_suppress_onboarding` | Public | Live | ShouldAgree | Keeps client onboarding prompts consistent. |
| `client_kdf_iter` | Public | Live | MustAgree | Sets the accepted client KDF floor in builds that enable the test setting. |
| `ip_header` | Public | Live | MustAgree | Chooses address evidence for rate limiting and device approval. |
| `_ip_header_enabled` | Public | Live | MustAgree | Derived from the header setting and determines if forwarded addresses can be used. |
| `ip_header_trusted_proxies` | DerivedSensitive | Live | MustAgree | Decides which proxies may supply client addresses used in security checks. |
| `icon_service` | Public | Restart | MustAgree | Chooses proxy versus redirect and the destination to which requested domains may be disclosed. |
| `_icon_service_url` | Public | Restart | MustAgree | Derives the redirect target from the service whose route is selected at startup. |
| `_icon_service_csp` | Public | Restart | MustAgree | Derives browser image policy from the service whose route is selected at startup. |
| `icon_redirect_code` | Public | Live | ShouldAgree | Sets redirect persistence and client compatibility for icon responses. |
| `icon_cache_ttl` | Public | Live | ShouldAgree | Keeps positive cache expiry and cached-icon availability consistent across replicas using the shared cache. |
| `icon_cache_negttl` | Public | Live | ShouldAgree | Keeps negative cache expiry and retries consistent across replicas using the shared cache. |
| `icon_blacklist_regex` | DerivedSensitive | Live | MustAgree | Legacy fallback for the outbound domain and address blocklist. |
| `icon_blacklist_non_global_ips` | Public | Live | MustAgree | Legacy fallback for the outbound non-global address restriction. |
| `http_request_block_regex` | DerivedSensitive | Live | MustAgree | Blocks outbound destinations. The regex cache compares the current value every use. |
| `http_request_block_non_global_ips` | Public | Live | MustAgree | Restricts outbound access to internal addresses. |
| `disable_2fa_remember` | Public | Live | MustAgree | Disables the remembered-factor shortcut at login. |
| `two_factor_remember_days` | Public | Live | MustAgree | Sets the lifetime of newly issued remember tokens. |
| `webauthn_2fa_prefer_user_verification` | Public | Live | MustAgree | Reads the verification preference for each new MFA registration or login challenge. |
| `authenticator_disable_time_drift` | Public | Live | MustAgree | Controls acceptance of adjacent TOTP time windows. |
| `passkey_login_extra_origins` | Public | Live | MustAgree | Expands trusted passkey origins. Passkey login rebuilds its verifier per operation. |
| `experimental_client_feature_flags` | Public | Live | MustAgree | Alters client feature and protocol behavior, including identity flows. |
| `require_device_email` | Public | Live | MustAgree | Requires successful notification before a new-device login completes. |
| `reload_templates` | Public | Restart | MustAgree | Switches to per-render reads and controls the debug-only static override route when Rocket starts. |
| `log_level` | Public | Restart | MustAgree | Can enable credential-bearing external transport traces and controls both Rocket request logging and DB instrumentation. |
| `database_conn_init` | DerivedSensitive | Reinitialize(DatabasePool) | MustAgree | Configures SQL session semantics, which can change the namespace or transaction behavior. |
| `disable_admin_token` | Public | Restart | MustAgree | Permits admin authentication bypass and participates in startup route selection. |
| `allowed_iframe_ancestors` | DerivedSensitive | Live | MustAgree | Permits embedding the vault in other origins. |
| `allowed_connect_src` | DerivedSensitive | Live | MustAgree | Permits scripts at the vault origin to connect to additional endpoints. |
| `login_ratelimit_seconds` | Public | Reinitialize(RateLimiters) | MustAgree | Sets the refill interval of the process-local login and MFA budget. |
| `login_ratelimit_max_burst` | Public | Reinitialize(RateLimiters) | MustAgree | Sets the burst allowed against password and second-factor checks. |
| `unauthenticated_ratelimit_seconds` | Public | Reinitialize(RateLimiters) | MustAgree | Sets the refill interval for unauthenticated lookups and requests. |
| `unauthenticated_ratelimit_max_burst` | Public | Reinitialize(RateLimiters) | MustAgree | Sets the burst allowed against unauthenticated endpoints. |
| `admin_ratelimit_seconds` | Public | Reinitialize(RateLimiters) | MustAgree | Sets the refill interval of the administrator login budget. |
| `admin_ratelimit_max_burst` | Public | Reinitialize(RateLimiters) | MustAgree | Bounds bursts of admin credential guesses. |
| `admin_session_lifetime` | Public | Live | MustAgree | Sets the lifetime of new administrator cookies and tokens. |
| `org_groups_enabled` | Public | Live | MustAgree | Enables group membership rules that affect access to organization vaults. |
| `experimental_custom_roles` | Public | Live | MustAgree | Enables enforcement of stored custom role grants. |
| `increase_note_size_limit` | Public | Live | ShouldAgree | Keeps secure-note validation portable between replicas. |
| `_max_note_size` | Public | Live | ShouldAgree | Derived input-size limit read during write validation. |
| `enforce_single_org_with_reset_pw_policy` | Public | Live | MustAgree | Gates a policy that grants organizations account recovery powers. |
| `sso_enabled` | Public | Live | MustAgree | Determines whether OIDC can authenticate users and continue sessions. |
| `sso_only` | Public | Live | MustAgree | Can disable native sign-in and refresh where the policy applies. |
| `sso_signups_allowed` | Public | Live | MustAgree | Controls account admission through a federated provider. |
| `sso_signups_match_email` | Public | Live | MustAgree | Controls linking an existing account to a provider identity by email. |
| `sso_allow_unknown_email_verification` | Public | Live | MustAgree | Determines whether an unproven provider email may be accepted for linking. |
| `sso_client_id` | DerivedSensitive | Reinitialize(OidcClient) | MustAgree | Binds identity operations and token audience to the selected client registration. |
| `sso_client_secret` | Secret | Reinitialize(OidcClient) | MustAgree | Authenticates the cached OIDC client during provider exchanges. |
| `sso_authority` | DerivedSensitive | Reinitialize(OidcClient) | MustAgree | Chooses the trusted issuer and discovery endpoints. |
| `sso_scopes` | Public | Live | MustAgree | Determines requested claims and offline refresh capabilities. |
| `sso_authorize_extra_params` | DerivedSensitive | Live | MustAgree | Changes the authorization request, including provider controls. |
| `sso_pkce` | Public | Live | MustAgree | Controls verifier use in the upstream authorization and code exchange. |
| `sso_audience_trusted` | DerivedSensitive | Live | MustAgree | Broadens which ID token audiences are accepted. |
| `sso_callback_path` | DerivedSensitive | Reinitialize(OidcClient) | MustAgree | Derived from the canonical domain and retained as the client's redirect URI. |
| `sso_master_password_policy` | Public | Live | MustAgree | Sends the configured master-password requirements to SSO clients. |
| `sso_auth_only_not_session` | Public | Live | MustAgree | Controls whether continued access depends on the provider's session. |
| `sso_trusted_device_encryption` | Public | Live | MustAgree | Enables the device-based key delivery and decryption path. |
| `sso_client_cache_expiration` | Public | Reinitialize(OidcCache) | MustAgree | Sets the lifespan of cached issuer metadata and client credentials. |
| `sso_debug_tokens` | Public | Live | MustAgree | Controls logging of sensitive OIDC tokens and responses. |
| `_enable_yubico` | Public | Live | MustAgree | Determines whether YubiKey is available as an MFA method. |
| `yubico_client_id` | DerivedSensitive | Live | MustAgree | Identifies the MFA provider registration. |
| `yubico_secret_key` | Secret | Live | MustAgree | Authenticates requests to the Yubico verifier. |
| `yubico_server` | DerivedSensitive | Live | MustAgree | Selects the trusted service that receives one-time passwords. |
| `_enable_duo` | Public | Reinitialize(Scheduler) | MustAgree | Enables the Duo factor and determines whether to register its context cleanup. |
| `duo_ikey` | DerivedSensitive | Live | MustAgree | Selects the deployment's Duo MFA integration. |
| `duo_skey` | Secret | Live | MustAgree | Signs the Duo client authentication assertion. |
| `duo_host` | DerivedSensitive | Live | MustAgree | Selects the Duo MFA authority. |
| `_enable_smtp` | Public | Live | MustAgree | Enables the delivery path used by account verification, recovery and MFA. |
| `use_sendmail` | Public | Live | MustAgree | Chooses the transport for security-sensitive email and affects email MFA defaults. |
| `sendmail_command` | Public | Live | MustAgree | Chooses the local executable that can read every outgoing message. |
| `smtp_host` | DerivedSensitive | Live | MustAgree | Chooses the server receiving account links, MFA codes and SMTP credentials. |
| `smtp_ssl` | Public | Live | MustAgree | Legacy input to the SMTP security mode. |
| `smtp_explicit_tls` | Public | Live | MustAgree | Legacy input to the SMTP security mode. |
| `smtp_security` | Public | Live | MustAgree | Determines whether security mail and credentials must traverse TLS. |
| `smtp_port` | Public | Live | MustAgree | Selects the relay listener that receives security mail. |
| `smtp_from` | DerivedSensitive | Live | MustAgree | Selects the sender identity for account and security messages. |
| `smtp_from_name` | DerivedSensitive | Live | ShouldAgree | Sets the display name used for mail branding. |
| `smtp_username` | DerivedSensitive | Live | MustAgree | Selects the relay login for security mail. |
| `smtp_password` | Secret | Live | MustAgree | Authenticates to the relay responsible for security mail. |
| `smtp_auth_mechanism` | Public | Live | MustAgree | Chooses which relay authentication mechanisms are permitted. |
| `smtp_timeout` | Public | Live | ShouldAgree | Times connection attempts to the common mail service. |
| `helo_name` | DerivedSensitive | Live | ShouldAgree | Sets the identity advertised to the SMTP server at greeting. |
| `smtp_embed_images` | Public | Live | ShouldAgree | Chooses how email logos are loaded by mail clients. |
| `_smtp_img_src` | DerivedSensitive | Live | ShouldAgree | Derives the email logo URI from the embed choice and canonical domain. |
| `smtp_debug` | Public | Reinitialize(Logger) | MustAgree | Selects SMTP tracing at logger setup, potentially logging credentials. |
| `smtp_accept_invalid_certs` | Public | Live | MustAgree | Can disable certificate verification for mail carrying credentials and account tokens. |
| `smtp_accept_invalid_hostnames` | Public | Live | MustAgree | Can disable SMTP endpoint identity verification. |
| `_enable_email_2fa` | Public | Live | MustAgree | Governs availability of the email second factor, with a mail-dependent default. |
| `email_token_size` | Public | Live | MustAgree | Sets the strength of newly generated email MFA codes. |
| `email_expiration_time` | Public | Live | MustAgree | Bounds accepted email MFA code age. |
| `email_attempts_limit` | Public | Live | MustAgree | Bounds guesses before issuance of a replacement MFA code. |
| `email_2fa_enforce_on_verified_invite` | Public | Live | MustAgree | Determines whether a verified invitation registers email MFA. |
| `email_2fa_auto_fallback` | Public | Live | MustAgree | Determines whether a fallback factor may be configured during login. |

### Site

| Field | Sensitivity | Refresh | Consistency | Reason |
| --- | --- | --- | --- | --- |
| `dns_prefer_ipv6` | Public | Live | Free | Orders lookup results for site reachability. It applies on lookup, including before config load via environment. |

### Replica

| Field | Sensitivity | Refresh | Consistency | Reason |
| --- | --- | --- | --- | --- |
| `tmp_folder` | Secret | Restart | Free | Sets Rocket's local upload scratch directory. Its default can inherit S3 URI options. |
| `job_poll_interval_ms` | Public | Reinitialize(Scheduler) | Free | Controls local worker eligibility at launch and the delay between ticks after launch. |
| `icon_download_timeout` | Public | Reinitialize(IconClient) | Free | Sets the timeout captured by the process-wide icon HTTP client. |
| `extended_logging` | Public | Reinitialize(Logger) | Free | Selects the local log layout at logger setup. |
| `log_timestamp_format` | Public | Live | Free | The extended formatter reads this on each log record. |
| `use_syslog` | Public | Reinitialize(Logger) | Free | Selects a local syslog sink at logger setup, depending on platform and feature. |
| `log_file` | Public | Reinitialize(Logger) | Free | Selects and opens a local log file at logger setup. |
| `enable_db_wal` | Public | Restart | Free | Alters standalone SQLite journal setup during migration. Server databases ignore it. |
| `database_idle_timeout` | Public | Reinitialize(DatabasePool) | Free | Sets the idle lifetime captured by the replica's pool. |
| `database_max_conns` | Public | Reinitialize(DatabasePool) | Free | Sizes the process's pool and checkout semaphore. |
| `database_min_conns` | Public | Reinitialize(DatabasePool) | Free | Sets the process's retained idle connections. |
