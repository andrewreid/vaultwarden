# IAM-04 — Separate outages from credential rejection

The authority must answer a required check before a request can proceed. An optional SQL lookup returns `Ok(None)` only for Diesel's `NotFound`. Other query failures retain their typed error. Authentication handlers and guards use the database error kind and, when available, SQLSTATE. Invalid request identifiers are rejected before they reach a database query that depends on account existence. Existing credential checks still handle verified absence, bad credentials, disabled accounts, stale stamps and unsupported policies.

The response is HTTP **503**, `Content-Type: application/json`, `Retry-After: 5`, `Cache-Control: no-cache, no-store, max-age=0`, and the body `{"error":"temporarily_unavailable"}`. The five-second retry hint is fixed. [NET-01](NET-01-client-proxy-requirements.md) requires preserving no-store and supplies no retry interval. The hint describes the service condition. A lost write response can still be ambiguous, so proxies must follow NET-01's replay rules.

The small `Error` change retains diagnostic information privately, adds an auth-specific mapping for Diesel errors, and uses one representation in the Rocket 503 catcher and the handler responder. Existing rejection responders and logging still run when the auth check reaches a rejection.

## Failure classification

| Condition | Response |
| --- | --- |
| Connection pool unavailable | 503 on every backend |
| PostgreSQL connection loss, rollback, resource/lock failure, operator intervention or system I/O error | 503 for the relevant typed Diesel errors or SQLSTATE classes 08, 40, 53, 57, 58 and `55P03` |
| MySQL or MariaDB connection loss, lock timeout, read-only error or full disk | 503 for the relevant typed Diesel errors, transaction interruption `70100`, or a recognized transient diagnostic when the SQLSTATE is generic |
| SQLite lock or storage failure without a distinct Diesel error kind | 503 |
| Optional SQL lookup completes with `NotFound` | Existing behavior for an absent record, including genuine credential rejection |
| Malformed identifier | Existing 400 response family. The unauthenticated approval creation and email 2FA routes reject uniformly before account lookup. |
| NUL in a password-grant or prelogin email | Password grant returns the existing credential rejection. Prelogin returns the existing unknown-email KDF response. |
| Driver encoding, serialization, length, or constraint error | 500 for unexpected database errors. Identifiers rejected by application validation receive 400. |
| Provider unreachable, timeout, 408, 429, 5xx, `server_error` or `temporarily_unavailable` | 503 |
| Provider rejects a credential, including token endpoint `invalid_grant`, plain 400/401 during code exchange, or userinfo 401/403 during login | Existing rejection. A refresh userinfo 403 still signals a provider or scope configuration problem. |
| Provider `invalid_client` | 503 for an operator configuration problem |
| Required new-device notification or email 2FA transport failure | 503 |

A missing relation is an internal error on PostgreSQL and the MySQL family when the driver supplies the specific SQLSTATE. Diesel exposes MySQL/MariaDB SQLSTATE and selected error kinds. Its public error interface omits the native driver number. For generic MySQL-family errors such as `HY000`, only recognized transient English diagnostic prefixes return 503. These cover connection loss or reset, lock timeout and deadlock, shutdown and interruption, read-only operation, a full disk, concurrent record changes, and statements that need to be prepared again. A server configured with translated messages uses the non-retryable response for server-side errors identified only by those prefixes. Specific constraint and data errors keep their classification. Collation conversion failures and incorrect string values use the non-retryable response. SQLite exposes selected constraint kinds and omits extended result codes, so validated queries with an unclassified SQLite error are retryable, including some permanent schema errors.

The MySQL diagnostic text is documented in the [client error reference](https://dev.mysql.com/doc/mysql-errors/8.4/en/client-error-reference.html) and [server error reference](https://dev.mysql.com/doc/mysql-errors/8.4/en/server-error-reference.html).

A checked-out PostgreSQL connection can outlive its server session. With Diesel 2.4.1, libpq 19.0 and PostgreSQL 18.7, a first prepared statement after session termination produced `ClosedConnection` with SQLSTATE `57P01`. A first `batch_execute("SELECT 1")` instead produced `ClosedConnection` without SQLSTATE. Subsequent commands on that same connection produced `UnableToSendCommand`, no SQLSTATE, and exactly `no connection to the server\n`. Vaultwarden's `DbConn::transaction` starts with `batch_execute("BEGIN")`: after the connection is already known to be broken this also produces `UnableToSendCommand`. Diesel's own transaction-manager API can instead produce `BrokenTransactionManager`; that is not how Vaultwarden starts this transaction. Terminating an idle pooled session before checkout without a health check gave the same prepared-statement sequence.

A loopback TCP proxy also reproduced failures on the first large prepared statement after socket closure. A 16 KiB parameter after a reset and a 2 MiB parameter after a clean close produced `UnableToSendCommand` without SQLSTATE and a diagnostic beginning `server closed the connection unexpectedly\n`, followed by libpq's abnormal-termination explanation. A TLS peer closed without `close_notify` produced `SSL error: unexpected eof while reading\n`: `ClosedConnection` for 16 KiB and `UnableToSendCommand` for 1 MiB. A large TLS reset also accumulated repeated server-closed diagnostics. These sizes describe the local reproduction, not thresholds guaranteed by libpq or the operating system.

`ClosedConnection` and `BrokenTransactionManager` already return 503 at IAM-04 boundaries. For `UnableToSendCommand`, the classifier requires PostgreSQL, no SQLSTATE, and either exact `no connection to the server\n`, exact `SSL error: unexpected eof while reading\n`, or the anchored `server closed the connection unexpectedly\n` prefix. The kind alone is insufficient: Diesel also uses it for protocol failures such as too many bind parameters. Other diagnostics and existing constraint, syntax, data and serialization classifications keep their responses. A translated libpq diagnostic does not match this English allow-list and remains 500 for this error kind. SQLite and MySQL/MariaDB behavior is unchanged.

These changes apply only where `Error::auth_storage` maps the database error: the login/token and refresh handlers, authentication and authorization guards, and the other IAM-04 paths enumerated in the before-and-after table below, including authoritative sync/profile reads, individual cipher reads and Send access. A database error outside those boundaries, including one propagated only through `map_res`, retains its previous response. This mapping scope also applies in standalone deployments.

The regression in `tools/fault-environment/iam04.test.mjs` holds required new-device SMTP delivery after SQL checkout, stops and restarts PostgreSQL, then releases delivery. The final device save retries on the same dead connection and must return the complete 503 response without tokens and leave the device row unchanged from the SMTP barrier. The scenario depends on the retry loop in `Device::save`; classifier unit tests pin the individual diagnostic arms. The same valid login and sync succeed after recovery. Before this follow-up, that scenario returned 500. Run it with `VW_BASELINE_BIN=/absolute/path/to/vaultwarden node --test tools/fault-environment/iam04.test.mjs` using a PostgreSQL build.

Device identifiers are opaque. Login permits empty identifiers and follows the column limits of 36 characters on MySQL and MariaDB, 40 on PostgreSQL, and no length limit on SQLite. The approval table has a 36-character column on PostgreSQL. Both unauthenticated routes reject NUL before account lookup.

The compatibility differences from standalone `main` include the following.

- At the `Error::auth_storage` boundaries described above, a PostgreSQL statement with an allow-listed dead-connection diagnostic returns 503 instead of 500, including standalone deployments. Database errors propagated only through `map_res` keep their previous response.
- A NUL in a login device identifier gets 400 on SQLite, MariaDB, and MySQL. Previously those logins could succeed. PostgreSQL already rejected this input.
- Values refused by the database, such as a NUL in a PostgreSQL device name, a MySQL-family approval key longer than its column allows, or a value unrepresentable in a `latin1` column, get 500 where the previous response was 400.
- An oversized MariaDB field above `max_allowed_packet` yields 503 when it causes the connection to be lost.
- A failed final save after required mail was delivered returns 503 without tokens. Retrying the same sign-in sends another notice.

## Before and after

“Previously” is the behavior on `7911825b`, including the [IAM-01 findings](IAM-01-authentication-state.md#outages-that-look-like-something-else) and the existing [PostgreSQL interruption fixtures](DB-01-consistency-boundaries.md#interruption-tests). “503” refers to the full response above.

| Path | Failure | Previously | IAM-04 | Client effect |
| --- | --- | --- | --- | --- |
| Bearer `Headers` and derived guards | Pool unavailable | 401 from the guard | 503 | JavaScript sync avoids the final 401 logout branch. Mobile avoids the 401-driven refresh and replay. |
| Bearer `Headers` | Device or user query fails | 401, invalid device or missing user | 503 | Same as pool failure. A successful lookup is required before stamp comparison. |
| Org member, owner, admin and permission guards | Membership query fails | 401, current user is not a member | 503 | An authenticated request fails without a logout-triggering status. |
| Collection read, users, edit, delete and loose-manager guards | Collection or assignment query fails | 404 for a specific collection or 401 on the loose guard. Some checks fell back to empty results. | 503 | The client can distinguish a failed decision from missing access. |
| Server admin cookie guard and routes | Pool unavailable after cookie validation | Default 503 from the route | 503, same cookie | The valid admin session remains usable. The cookie guard itself verifies the JWT locally. |
| Notification WebSocket and signed file links | SQL is unavailable | These credential checks are local | Same existing result | Session, transport and file fencing remain with AVL-04. |
| Public org API token guard | Pool or key query fails | 401, database error or invalid client ID | 503 | Directory callers receive a service error. JWT, organization and key identity must all match. |
| Known-device and prelogin | User or device query fails | 200, unknown device or fallback KDF | 503 | The client receives a failed lookup without an invented device or KDF setting. |
| Password and device approval grants | User or approval lookup fails | 400, bad credentials or missing approval | 503 | Login stops without changing the verified-credential path. |
| Device approval creation, polling and approval decision | Device, user or approval query/write fails | 400, missing request or generic write error. The pending-list read could return 500. | 503 | No approval is read or signaled as successful without authoritative state. |
| Personal and organization API-key grants | Account, device or key query fails | 400, invalid client ID or error saving device | 503 | No credential is issued or replaced. The personal API-key client can repeat its normal grant when the service returns. |
| Passkey grant | Account, credential or policy query fails | 400, invalid credential, 500 from a failed factor list, or an empty policy decision | 503 | Passkey proof and required policy evidence remain mandatory. |
| Password, approval, passkey and SSO issuance | Device lookup or write, policy, account-key or decryption lookup fails | Missing device could be treated as new. A failed write returned 400. Selected reads could panic or produce incomplete response metadata. | 503 | No new access or refresh credential is returned from an incomplete issuance. |
| The token endpoint | Pool unavailable, any grant | Default 503 | 503 | The body and retry hint are consistent across grants. |
| Native or SSO refresh | Device/account lookup or first write fails | 400 `invalid_grant` | 503 | JavaScript, Android and iOS avoid the terminal refresh branch. The original refresh token remains usable after recovery if still valid. |
| Native or SSO refresh | Final device write fails | 400 with the error-saving-device body, without `invalid_grant` | 503 | No new token pair reaches the client. An IdP might have completed its exchange. |
| OIDC authorize/callback/code exchange | SSO state query or write fails | 400, missing/invalid state or generic write failure | 503 | Browser binding still applies. A callback retains its binding cookie if the SQL write fails. |
| OIDC discovery, code exchange and userinfo | Provider connection, timeout, 408, 429 or 5xx | Discovery 503. Code exchange or login userinfo 400. | 503 | A provider error body cannot turn its 5xx into a credential rejection. |
| Provider-backed refresh and refresh userinfo | Provider connection, timeout, 408, 429 or 5xx | 503 with legacy body. Transient exchange errors could be cached. | 503 | The client keeps its session and can reattempt after recovery. The cache still deduplicates successful exchanges. |
| Provider-backed refresh | Provider gives a verified 400/401 `invalid_grant` | 400 `invalid_grant` | 400 `invalid_grant` | Clients take their existing logout path. |
| TOTP, email, WebAuthn and protected-action verification | Factor, challenge, pending state or replay-state query/write fails | 400, missing/invalid factor or generic storage error. The initial factor-list query could panic and return 500. | 503 | No factor is verified through missing evidence. Required replay state must be stored. |
| Recovery code or removing the last factor | Required org 2FA policy query fails | A failed recovery policy read could be treated as empty. Factor settings read the policy after deletion. | 503 | The policy read succeeds before the factor is removed. Concurrent settings removals are serialized by the account lock, and membership changes commit with factor removal. The audit event keeps its organization recipients from before revocation and is written after commit. |
| Individual cipher read | Main row, folder, favorite, archive, attachment or user collection query fails | A failed read could look like a missing item or return 200 with incomplete metadata. | 503 | No incomplete item payload is issued. |
| Sync and profile | An authoritative organization, cipher, folder, favorite, archive, attachment, collection, Send, policy or decryption read fails | Some reads returned an incomplete 200. Others returned 500. | 503 | The client receives no replacement cache data. |
| Member restoration, personal ownership and single-organization checks | Policy, membership or count read fails | A policy could look absent or inapplicable. A failed count could look like zero. | 503 | No permission decision is taken from missing evidence. |
| Emergency trusted contacts | Account lookup fails during an invitation read | 200 with contacts missing. An invitation could be removed. | 503 | Invitation state is kept. |
| Required device notification and sending email 2FA codes | SMTP or sendmail transport fails | 400 | 503 | Required delivery still gates login. The client can request another code after recovery. |
| Duo second factor | Required account lookup or context consumption fails | 400 or fallback to default provider keys. | 503 | SQLite faults verify the failed lookup and that a valid context may only be returned after deletion. |
| YubiKey second factor | Required remote verification is temporarily unavailable | 400 | 503 | Loopback verifies transport refusal separately from a locally unregistered key. |
| Send access grant and access route | Send/OTP query or required count update fails | 404, missing/inaccessible Send, or 400 from a failed count update | 503 | No grant or successful access response is produced from an unknown decision. A count update may already have committed. |

For required device mail, the server completes the response reads, sends mail outside a write transaction, then saves the device and issues credentials. If delivery succeeds and the save fails, a retry can send another notice. Best-effort mail starts after the device save and required reads succeed. The SQLite fixture holds SMTP delivery and verifies that another account can write during the wait. The email 2FA fixture also verifies 503 and successful delivery after recovery.

The OIDC HTTP client retains its ten-second per-request timeout. No production database timeout or retry is introduced here. Pausing PostgreSQL can stall an already dispatched query, including the database's own timers. FND-04 therefore pauses in-flight work and terminates the blocked sessions after resuming it. DB-07 owns bounding a stalled database I/O path and its recovery. The SSO userinfo request follows a single-use code exchange. If that code was spent before the outage surfaced, the user may need to start a fresh authorization. IAM-05 owns provider exchange and rotation ambiguity across processes.

Refresh preserves the existing initial device touch before checking the account or contacting the provider. A later failure can therefore leave the activity timestamp advanced. It yields no local renewal or refresh-token rotation to the caller. A provider can rotate its own token before the final database write fails. An acknowledged provider response retains the existing 30-second process-local cache. IAM-05 covers the existing full-row device-save race with revocation.

The MySQL/MariaDB SSO account-matching defect is described in [IAM-01](IAM-01-authentication-state.md#findings) and [IAM-02](IAM-02-identity-proof.md#hand-offs). The association queries keep their existing matching rules. A SQL error is now a failed lookup. DB-06 owns the insert-only signup change.

## Fail-closed proof

| Guard or proof | Required evidence | Check |
| --- | --- | --- |
| `Headers` | Valid claims plus device, user and matching stamp or existing route exception | The SQLite account and device read faults and the two-replica fault test reject authenticated work with 503. Existing missing-device, expired-token and security-stamp fixtures cover verified rejection. |
| `OrgHeaders`, `OrgMemberHeaders`, `AdminHeaders`, `OwnerHeaders` and custom permission guards | Membership lookup and existing status, role and permission tests | SQLite probes cover owner access, nonmember rejection, restricted member denials and an unavailable membership query for every generated permission guard. |
| Collection and manager guards | Confirmed membership and any required collection/assignment checks | SQLite collection read, users, edit and delete probes return 503 if the collection check fails. False or missing permission follows the existing denial. |
| Admin cookie | Valid admin JWT, then an available connection for a database route | SQLite pool exhaustion returns 503 without a replacement cookie. The original cookie succeeds on recovery. |
| `PublicToken` | Signed unexpired org claim and the corresponding current SQL key | The organization API-key test covers a valid key, an invalid token, and failure of the authoritative lookup. |
| `SendHeaders` and Send access | Signed unexpired claim plus current accessibility, applicable OTP or password, and the count update when required | Synthetic Send probes cover valid access, invalid token, unavailable Send authority and access after restoration. The PostgreSQL count-write witness checks that an ambiguous 503 cannot be replayed as successful access. |
| Login and second factor | Primary proof and any required policy, challenge, replay state and device checks | Existing healthy and rejection fixtures plus SQLite and PostgreSQL dependency faults. A failed recovery policy lookup leaves TOTP required and the recovery code usable on the next attempt. In a PostgreSQL overlap, the second factor removal waits for the first, then enforces the policy when no factors remain. |
| Refresh | Verified grant, device/account, applicable provider proof and successful required saves | SQLite and PostgreSQL fixtures isolate pool, query and write failures. The two-replica witness compares the entire authoritative device row across the lookup and checkout faults. The OIDC stub distinguishes provider failure from an OAuth refusal. |

## Client cache proof

The two-replica scenario starts from a real encrypted sync result. It applies the JavaScript, Android and iOS HTTP decisions documented in [IAM-01](IAM-01-authentication-state.md#what-clients-do-with-it) and [NET-01](NET-01-client-proxy-requirements.md). The script keeps the same tokens and cached item through 503s from a terminated database query and a pool outage. After the database returns, it refreshes on one replica with the retained token and syncs on the other without signing in again. A genuine `invalid_grant` exercises the terminal session branch. Separate PostgreSQL query faults verify the exact response and cache retention when individual sync reads fail after authentication, including profile memberships and cipher metadata. The proof covers cache retention across a retryable HTTP failure. Actual offline unlock, reload and OS persistence are IAM-06 evidence.

The OIDC fixture exercises a 502 carrying a misleading OAuth body, a request deadline and recovery with the same refresh token. A real 401 `invalid_grant` ends the session. Password, passkey and personal API-key authentication and their supported renewals make no IdP requests during the fixture outage.

## Hand-offs

- **AVL-03** can use 503 dependency observations as inputs to readiness proof. It must establish whether the current authority is readable and writable.
- **AVL-04** owns admission and fencing during isolation, including existing connections and safe re-entry.
- **NET-02** must provision matching `DOMAIN`, signing key material and deployment secrets so that cryptographic rejection still means what clients expect.
- **DB-07** owns connection and statement deadlines, evacuation of stale sessions, and connection-pool behavior during recovery.
- **IAM-05** owns simultaneous revocation and refresh, coordination of provider rotation, and portable continuation. A Duo context is consumed before the provider health check and exchange, so a later outage requires a new Duo flow. A provider `server_error` recorded on the OIDC authorization state keeps that attempt failed until the state expires.
- **CFG-09** owns the HTML admin error experience. Admin pages can currently display the JSON 503 response.
- **DB-06** owns registration and email-change writes when an account lookup cannot establish that an address is free.
- The follow-up to [DB-05](DB-05-atomic-key-rotation.md#for-other-packages) for organization recovery and emergency takeover owns taking emergency access to an account when organization membership cannot be read or removed.
- **IAM-06** owns stock-client offline unlock qualification.

## Evidence commands

- `cargo fmt --all -- --check`
- `cargo clippy --profile ci --workspace --all-targets --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode`
- `cargo test --features sqlite,mysql,postgresql`
- `tools/standalone-baseline/run.sh sqlite` and `tools/standalone-baseline/run.sh postgresql`
- `node --test tools/fault-environment/iam04.test.mjs` with the lab database and `VW_BASELINE_BIN` set

The historical IAM-01 snapshots stay available. The two new outage snapshots record the new wire behavior. PostgreSQL continues using DB-01's historical observations and selects the 503 target for session queries and writes, authoritative sync queries, organization policy decisions, and emergency contact reads.

## Mutation checks

Each disposable mutant built successfully and the corresponding fixture failed.

| Deliberate defect | Rejecting fixture |
| --- | --- |
| Return 401 on guard pool failure | SQLite pool without a free connection |
| Return 401 on a guard query error | SQLite database failure |
| Treat a failed membership query as missing membership | SQLite guard and grant matrix |
| Treat a failed refresh-device query as an unknown device | SQLite database failure |
| Drop the typed error on the first refresh-device write | SQLite database failure |
| Treat provider code-exchange 5xx as rejection | OIDC dependency error and recovery |
| Treat provider userinfo 5xx as rejection | OIDC dependency error and recovery |
| Treat provider refresh 5xx as rejection | OIDC dependency error and recovery |
| Omit the retry hint | SQLite guard and grant matrix |
| Turn verified refresh rejection into 503 | SQLite refresh tokens |

For the dead-connection follow-up, ten additional classifier mutants compiled and were killed by the classifier unit tests, with zero survivors: disabling the rule; removing either the MySQL exclusion or the no-SQLSTATE requirement; using substring, prefix or suffix matching; trimming the diagnostic; inverting the diagnostic comparison; accepting every send failure; and dropping the diagnostic's newline. The disposable harness compiled the classifier and its unchanged unit tests directly from `src/error.rs`, linked against the same Diesel and Rocket build artifacts.

The large-write follow-up added twelve more disposable mutants, all compiled and killed with zero survivors: remove each of the three diagnostics; remove the PostgreSQL or no-SQLSTATE guard; accept both non-MySQL backends; use a substring or omit the line delimiter for the server-closed diagnostic; use substring or prefix matching for TLS EOF; use substring matching for no-connection; and require the server-closed diagnostic to equal only its first line. The same extracted-source harness ran the updated unit tests.

## Statement-level regression checks

| Branch | Fault evidence |
| --- | --- |
| Login device lookup | PostgreSQL device read returns 503 and leaves no device row. |
| Passkey factor requirement | PostgreSQL factor-list read returns 503. |
| TOTP replay state | A separate PostgreSQL replay-state read fails. The valid code works when the database recovers and a replay is refused. |
| SSO identity and email association | Independent PostgreSQL statements fail in separate requests. |
| Best-effort user event | The PostgreSQL event insert fails and the original valid login still succeeds. |
| Master password policy | The PostgreSQL policy read fails and normal login succeeds after recovery. |
| Duo context consumption and user lookup | SQLite model tests isolate each failure. |
| OIDC callback `server_error` | A provider callback refusal is retryable at the token endpoint. |
| Approving device | The trusted-device response requires the PostgreSQL device list. |
| Pending email login | A failed PostgreSQL read prevents sending the code. The same client sends it after recovery. |
| YubiKey verification | A local transport refusal is retryable. An unregistered key still fails. |

The follow-up regression fixtures cover best-effort mail ordering, required-mail delivery, database-family device ID limits, policy dependencies, the password-reset membership count, and auditing and clearing remembered devices during factor removal. On isolated `latin1` MySQL and MariaDB schemas, first SSO sign-in, device sign-in, and approval requests reject unrepresentable values without a retry hint. Separate connection-loss cases return the full 503 response during the request guard, sync, password login, approval device lookup, token refresh, and known-device lookup.

The follow-up mutation runs caught premature best-effort mail delivery (L4), omitted disablement audit events (F6), and the three SQLSTATE classification variants (C2, C3, C5). The restore and password-reset fixtures also rejected response-classification variants (P7 and P8) when a failed query returned a credential rejection. The remaining statement-level assertions are regression tests.

The PostgreSQL follow-up caught these additional variants.

| Variant | Rejecting fixture |
| --- | --- |
| Treat NUL in an approval email as an ordinary lookup (M6) | The public approval route must return 400 without writing an event. |
| Treat NUL in an email-factor address as an ordinary lookup (M7) | The public email-factor route must return 400 without writing an event. |
| Return 500 for the final device save after required mail | The response must be 503 without tokens. The retry succeeds and delivers a second notice. |
| Return 400 for a failed current-policy read | The response must be 503 and the existing policy must be unchanged. |
| Treat a failed audit membership lookup as empty | Factor removal must return 503 and leave membership, factors and remembered state intact. |
| Return 400 for the Single Organization read when enabling Fill Assist | A failed lookup must return 503. A healthy lookup of a disabled prerequisite still returns 400. |
| Return 400 for the Single Organization read when enabling account recovery | A failed lookup must return 503. A healthy lookup of a disabled prerequisite still returns 400. |
