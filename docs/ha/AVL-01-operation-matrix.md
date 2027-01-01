# AVL-01 · Operation and capability matrix

[Work package](https://github.com/andrewreid/vaultwarden/wiki/HA-Availability-Policy#avl-01-define-operation-and-capability-matrix) · [Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#decide-per-operation) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

**Design for review.** Decide per operation on the replica doing the work. A server can safely answer sync yet be unable to refresh the session needed for the next sync. A healthy listener proves neither.

- **Target** throughout, except for explicitly sourced observations. P1–P3 use one PostgreSQL writer, Diesel, OpenDAL, one origin, managed policy and unchanged Bitwarden clients. Distributed configuration and historical viewing have separate gates. No new behavior or qualification is claimed.
- **Evidence** for today's behavior is the [source at 29263f6b](https://github.com/andrewreid/vaultwarden/tree/29263f6bd8ebaf305262c1fb56178519979aa60e) (line numbers below) or the named characterization and its stated limits. Relative to the wiki's `8c567d95`, the changes under `src/` are configuration, tests and the startup guard, including its module declaration. Wiki background at `4dfd97bb` includes the [campaign plan](https://github.com/andrewreid/vaultwarden/wiki/HA-Campaign-Plan) and [isolation proposal](https://github.com/andrewreid/vaultwarden/wiki/HA-Isolated-Site-Viewing).
- [FND-01 failure matrix and composition](FND-01-failure-contracts.md#failure-matrix) set the ceiling. [FND-05](FND-05-provider-rules.md#capabilities-and-combinations) sets provider requirements. **All** [FND-02 objectives, including C1–C13](FND-02-service-objectives.md#contestable-targets), are **proposed**. Use the selected profile and decision parameters in tests. A passing decision test approves no number.

## Modes

First distinguish external reachability from local admission. A client without a path sees O. Each running replica evaluates one of I, R, D and N for its own requests and jobs, including direct LAN traffic. A different site can have a different state.

| ID | State | Entry and exit |
| --- | --- | --- |
| O | Offline | External observation only. No process, site or network path to answer. A process unreachable from one client can still serve others or run jobs. A stopped process does no work. |
| I | Isolated | Positive fence in force, or this side held a serving grant and lost it (including unverifiable authority or an unbounded grant clock). Latch the fence, withdraw, close both hubs and stop effects. Neither local SQL nor restored connectivity clears it. Explicit release into private re-entry leads to R. |
| R | Recovering | No isolation latch and unadmitted. Includes startup or passive standby with no grant since start, private re-entry after a cleared fence, activation checks, drain and withdrawal for key or policy failure. An activating side losing a held grant enters I. |
| D | Degraded | Admitted with valid A, T, K and C but at least one impaired selected capability, missed distributed pull within bounds or lost peer. AVL-03 supplies peer loss from the controller's admitted membership and health observations. Peer loss alone changes mode, not required keys. Re-evaluate copy and transport evidence separately. |
| N | Online | Admitted with valid A, T, K and C and no D condition. Disabled features stay disabled. |

The wiki diagram also uses offline for the user experience after isolation. A reachable fenced side still returns I here. **No historical server data** in any mode (A6). Local unlock of an existing device cache is outside admission, with unknown age and no new trust, refresh, edits for replay or assurance of availability. See [client evidence](#client-evidence).

**Entry barrier.** Follow [FND-05 startup order](FND-05-provider-rules.md#startup-order) and [FND-01 recovery](FND-01-failure-contracts.md#fences-and-recovery). Invalid selection or failed bootstrap can exit before any listener. No fallback provider. For activation fence the previous side and sessions, verify the joint SQL and object point, promote once if necessary, retire pools, reconnect subscriptions, verify current release/revision even after a short gap (A7), keys, namespaces, required copies and representative operations privately. Admit gradually, then permit fresh claims. Do not use D to skip initial checks. A lagging candidate needs a recorded loss decision including revocations. Unknown history stops promotion. Preserve both histories on divergence. C2 governs forced promotion timing, C7 backup rebuild, neither grants authority.

## Evidence supplied to policy

The proposed verified evaluator is synchronous. Observers supply evidence bound to the deployment, site, authority generation, release and observation interval. Treat unknown, expired, contradictory or wrong-scope evidence as failed. An affirmative probe permits an attempt. Actual guard, transaction, storage and provider results can still veto it. Recheck before releasing data, issuing credentials, committing, completing a stream or submitting an external effect. No lock-free snapshot alone can fence in-flight work.

| Key | True only on this evidence | On loss |
| --- | --- | --- |
| A | Infrastructure controller identifies this serving side and current writer history, with old sessions and credentials fenced and a live grant. DB-07 verifies endpoint identity, role and timeline on the pool too. A ping, DNS change or writable session alone is insufficient. | I for lost authority. A verified writer lacking a required synchronous copy instead loses W. |
| T | Controller time correlated with monotonic elapsed time and a measured error bound inside the profile allowance. Check database time for leases and trusted time for JWTs, one-time codes, signed URLs and policy. | I if the grant cannot be bounded. If only a specific proof or deadline is uncertain, fail its key (for example F for a one-time code or AR for an attachment expiry that cannot be verified). |
| K | NET-02 and CFG-05 compare trusted deployment, exact PEM identity, origin including path, web release, secret versions, compatible build and schema. No per-node key creation. | R on mismatch. Never report a local key error as an invalid user token. |
| C | Managed release matched against trusted inputs, including normalized restrictions and schedule. A5 allows only declared compatible overlap. For a future distributed store verify the active revision, original expiry and activation barrier, independently of hints. | Stay valid through missed pulls **before** the cutoff below while A3 holds. Enter R at cutoff, drift, supersession or unknown restrictions. |
| Q | Application connection to the verified writer can obtain a complete authorized result within deadline. Include guard, membership, device, policy, revision and serialization queries. AVL-03 probes a real read and distinguishes a pool failure from leadership loss. | Deny Q and W. One failed required query vetoes that response even if the pool probe passed. A transfer verified independently under V needs no query. No standby, empty substitute or partial success. |
| W | Q plus write permission, controller evidence of the profile's required copies and bounded durable commit progress on that history. Confirm at commit. Include blocked synchronous waits even when the writer answers reads. | Fence mutations, new grants, push and workers. Independently verified reads and existing Bytes may continue. Both hubs degrade. |
| AR, SR | For attachments or Sends respectively, FIL-02/04 verify the intended namespace, credentials, client path and exact readable version against trusted completion evidence. For Bytes the version must match the grant using Q or V below. | No affected Grant or application Bytes. No inference from signing success or object existence alone. |
| V | Independent, authenticated binding of an existing application grant to its exact immutable version, scope and expiry, verifiable without SQL. Check against the version actually served. | Require Q to verify the grant-to-version mapping. No effect on new grants. |
| AW, SW | Per namespace, cross-replica visibility, usable write and cleanup path, recoverable versions, fenced old credentials and profile durability proved by backend status and cross-replica probes. Check scratch separately for uploads. | No affected Reserve, Upload, Delete or Purge. With copy loss alone AR or SR can still pass. Total namespace loss clears both bits for that namespace. |
| U | Writable local multipart scratch with enough capacity and valid limits. Check on allocation and through transfer. | Stop upload. Independent reservation and download need no scratch. |
| B | Dedicated current-writer listener subscribed, publish path healthy and gap checks passing for both hubs. BUS-03/05 observe reconnects, missing probes and incompatible envelopes. | Local delivery only, signal gap, resubscribe, request sync and check approvals separately. |
| H | Local upgrade, channel and recipient checks work for the requested hub. Probe each handshake independently and observe queue eviction. | Reject affected upgrades and suppress unchecked delivery. Retain established transports when possible. No effect on SQL admission. |
| P | Selected identity provider usable for this stage, with correct issuer, discovery, credentials and required exchange or userinfo response. Observe bounded request outcomes. | Only dependent SSO stages fail. An explicit, authoritative refusal differs from a timeout or provider configuration failure. |
| F | Current factor requirements known, required method usable and its state readable and conditionally consumable. Include configured origins, factor secrets, Duo health/exchange, Yubico response or other selected verifier. | Deny that proof. Unknown requirements never mean no MFA. |
| M | Configured mail transport usable, with bounded submission and positive acceptance when required. Probe transport and check actual submission. | Required mail fails the operation. Optional notice may be lost. No promise of inbox delivery. |
| L | Push identity token service and relay usable for the requested action. Check credentials, eligibility and actual relay acknowledgement. | Explicit registration or removal needing the relay fails. Best-effort delivery is lost independently. |
| J | Shared job store on the intended writer accepts conditional run operations. Eligible worker, current schedule, unique UTC occurrence and partition. After claim require matching owner, generation and unexpired lease in each transaction. | Suspend affected work and submissions, including in-flight batches. Resume only on fresh claims. |
| X | Operation-specific auxiliary path verified on use, such as HIBP when configured, the requested web asset or an isolated icon cache/fetch path. | Only that path fails. A verified absence retains its ordinary response. |

**Time and durability inputs.** Use [FND-02 withdrawal and restore](FND-02-service-objectives.md#withdrawal-and-restore-objectives), including the specific fault row. The proposed reference polls authority every 5 s with a 2 s error allowance. Stop at the earliest of controller expiry minus allowance, last successful check plus **C3 lapse**, or positive fencing (FND-02 boundary B, distinct from the bus bit). Promotion waits past expiry plus allowance or positive fencing. From the boundary, zero live responses, commits, upload completions, worker effects or new relay submissions from that side, including work already started. Cancel transfers and close sockets. Earlier relay acceptance can lead to later delivery. **C3 withdrawal** bounds visible withdrawal only. The proposed fast-failure budget is 5 s from refusal or transition to fenced, including at most 2 s acquisition and 2 s more cancellation/commit. A lost or interrupted answer is ambiguous.

Use [profile copy rules](FND-02-service-objectives.md#profiles-and-fixed-assumptions) with C1 for SQL and C6 for files, independently. No automatic downgrade. If C10 permits and an operator records single-site operation, retest against P1 and record the joint point and review deadline. Otherwise keep the affected bits false until copies return. Restore the strict rule when qualified. C8, C9, C12 and C13 affect workload and latency qualification only. Keep imports writer-local under the reference proposal. Forwarding alone leaves REL-03 open.

**Policy age.** Managed policy uses A5 release compatibility, with no cached-policy allowance. For REL-04 distributed policy, pull on startup, reconnect and A2 (proposed 30 s). The cutoff is `min(original expiry, last successful active-revision verification + A1 age selected by C3)`. Under A3 every admitted replica and worker must prepare or drain before activation. While this guarantee holds, a missed pull moves an admitted replica to D but **C stays true for every row strictly before cutoff**. Only verification age is bounded this way. No stale SQL, permissions or superseded restrictions. At or after cutoff C fails, as it does immediately on loss of the activation guarantee or known supersession. Withdraw into R, including workers, unless I already applies. Restart never renews age or expiry (A4). Always verify afresh before admission or re-entry (A7). See [A1–A7](FND-02-service-objectives.md#policy-and-configuration-age), [one lost pull](FND-02-service-objectives.md#consistency-checks) and [FND-05](FND-05-provider-rules.md#capabilities-and-combinations).

## Decision table

The 74 rows give 370 HA cells and 74 standalone controls. Expanding 23 conditional rows into 58 branches gives 109 distinct operation cases, or 436 local HA decisions across N, D, I and R before injecting faults.

Preserve the base ID `AVL01.<row>.<column>`. The columns are S (standalone), N, D, I, R and O. For rows marked `branch` use `AVL01.<row>.<branch>.<column>` for the exact case. The branch table lists each `row.branch`. A base ID on such a row names a family. Append a dot and sorted failed keys joined by `+` for a fault case, for example `AVL01.LOGIN.factor.D.B+F`. Row and branch IDs survive route renames. Join an operation and the steps that it requires with `+` before the column, in the order in which they run, for example `AVL01.USERDEL+PROOF.verify.D.F`. Where the branch of a conditional row can't be determined, `unresolved` takes its place, for example `AVL01.LOGIN.unresolved.D`. Single letters in **requirements** are evidence keys. Outcomes use words throughout.

The rules apply in this order. Their IDs are stable, the numbers only show the order.

1. `rule.standalone` **Standalone** bypasses policy entirely. `legacy` means unchanged dispatch even during outages. `absent` means no such operation. See [standalone](#standalone-control-and-gaps). All 74 O cells are external expectations (`unreachable`), outside the evaluator. Test them at the path or process boundary.
2. `rule.column` **Read the column.** `allow` admits an attempt, `run` a due worker step, `report` private capability status including negative readiness. `temp_error` is the FND-01 retryable service error (proposed HTTP 503, no credential error, no cache). `unsupported` is terminal for this profile (proposed 400 on authenticated managed actions, no public test routes). `defer` suspends work until eligible again. `skip` drops an optional effect without replay. Queue no client mutations.
3. `rule.check` **Resolve `check` in D.** Require all listed keys or the exact branch set below. W implies Q. `0` adds no requirement. Use either Q or V where marked. V is an alternative proof, so its absence alone with Q verified does not impair service. A, T, K and C gate admission globally, except private probes. Missing any required key means `temp_error` for requests, `defer` for jobs or `skip` for optional effects. Otherwise use N, subject to the socket rule. Use the literal outcome outside `check` except for the explicit `keep` override below. Reclassify immediately on global failure, even during D.
4. `rule.sockets` **Sockets.** For either hub, `open` requires Q and H. With both, loss of B or W gives `degraded` (connect with a delivery gap). For `keep`, retain an existing connection in D, `degraded` if any of Q, H, B or W fails. Suppress delivery without current recipient checks, revalidate before resuming and signal gaps. Do not force reconnect for a transient pool failure. In I or R `temp_error` applies to new upgrades and `close` replaces it for `keep`. Close on confirmed revocation or expired authorization in any mode. Ordinary transport loss remains possible.
5. `rule.effect` **Choose by effect before dispatch.** Resolve branches from trusted state, never from a failed lookup. If a required selector cannot be determined, use the missing-key result. Combine requirements for nested steps. Test independent notices separately after commit. A key absent from the resolved set cannot veto the operation. Re-evaluate if evidence changes in flight. Stop further unsafe effects, return `temp_error` if possible, otherwise terminate the stream and record ambiguity.
6. `rule.protocol` **Protocol checks remain mandatory.** Assume enabled features and eligible callers in the tables. Only verified rejection yields normal credential, permission, conflict or validation errors. A working challenge without an answer yields the ordinary prompt, no session. Missing evidence yields `temp_error` even on failure paths. Never synthesize a denial, login redirect, logout frame or successful empty response from an outage.

The last column indexes [client evidence](#client-evidence). The [route index](#route-index) assigns handlers to rows.

### Identity and accounts

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| PRE | Prelogin KDF, known device, registration link check | Q | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| CHAL | Sign passkey login options or SSO prevalidation | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| LOGIN | Password, device creation and session | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| DEVICE | Password grant with approved device request, consume once | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| PASSKEY | WebAuthn grant, consume assertion and update credential | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| PERSONAL | Personal API key, issue device access token | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| ORGKEY | Organization API key, issue organization token | W | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| START | OIDC authorization, record state and set binding | W P | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| CALLBACK | OIDC success or error callback, record result and clear binding | W | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| SSO | Authorization code, verify provider proof, link and redeem | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| MFA | Challenge preparation, factor verification and recovery during login | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| REFRESH | Native session renewal, including SSO authentication only | W | legacy | allow | check | temp_error | temp_error | unreachable | Refresh |
| FEDERATED | Provider-bound refresh or userinfo, persist session | W P | legacy | allow | check | temp_error | temp_error | unreachable | Refresh |
| REQUEST | Create, approve or deny device request | W | legacy | allow | check | temp_error | temp_error | unreachable | Approval |
| POLL | Request status, list or response, verify requester | Q | legacy | allow | check | temp_error | temp_error | unreachable | Approval |
| REGISTER | Registration token, finish, initial password or JIT completion | branch | legacy | allow | check | temp_error | temp_error | unreachable | Login |
| MAIL | Verification, recovery, email change, mailed hint or OTP issue | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| PROOF | Protected lookup, key retrieval, OTP check, enrollment options | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| FACTOR | Factor and passkey management including challenge state | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| ACCOUNT | Account, trust, key ID, password, stamp, settings and revocation changes | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| ROTATE | Rewrap vault and keys, serialize against concurrent edits | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| RELAY | Explicit push registration or removal with local state | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |

### Data and administration

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| SYNC | Complete vault and revision check | Q | legacy | allow | check | temp_error | temp_error | unreachable | Sync |
| READ | Other authorized metadata, vault, export and policy reads | Q | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| EDIT | Single personal edit, create, folder, archive or soft delete | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| COMPOUND | Multiple items or coupled metadata, folder and favorite changes | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| SHARED | Shared edit, share or collection assignment, all recipient revisions | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| IMPORT | Personal or organization vault import | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| ORG | Organization, membership, policy, group, collection, role and key changes | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| INVITE | Organization invitations or directory import with possible user cleanup | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| RECOVER | Organization recovery including mandatory notice | W M | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| CONTACT | Emergency trusted list and detail, conditional cleanup | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| VIEW | Emergency granted list, policies, approved view or takeover material | Q | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| EMERGENCY | Emergency grant transitions or takeover password change | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| EVENTS | Collect enabled client events | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| ADMINREAD | Admin pages, diagnostics, lists and details | Q | legacy | allow | check | temp_error | temp_error | unreachable | Admin |
| ADMIN | Admin cookie login/logout, SMTP test, user or organization action | branch | legacy | allow | check | temp_error | temp_error | unreachable | Admin |
| CONFIG | Managed policy save and reset disabled in application | excluded | legacy | unsupported | unsupported | temp_error | temp_error | unreachable | Admin |
| BACKUP | SQLite admin backup, absent in HA | excluded | legacy | unsupported | unsupported | temp_error | temp_error | unreachable | Admin |
| TEST | Unsafe test seeder excluded from HA builds | excluded | legacy | unsupported | unsupported | unsupported | unsupported | unreachable | None |

### Files and Sends

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| SEND | Text creation, owner changes and proven text-only removal | W | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| RECIPIENT | Send token, password or email code issue and consumption | branch | legacy | allow | check | temp_error | temp_error | unreachable | Send |
| TEXT | Recipient reads text, consume a use | W | legacy | allow | check | temp_error | temp_error | unreachable | Send |
| META | Recipient reads file metadata, advance revision without counting | W | legacy | allow | check | temp_error | temp_error | unreachable | Send |
| ARES | Reserve attachment metadata and quota | W AW | legacy | allow | check | temp_error | temp_error | unreachable | File |
| SRES | Reserve Send metadata and quota | W SW | legacy | allow | check | temp_error | temp_error | unreachable | File |
| AUP | Attachment completion, legacy upload or replacement | W AW AR U | legacy | allow | check | temp_error | temp_error | unreachable | File |
| SUP | Send completion and mismatch cleanup | W SW SR U | legacy | allow | check | temp_error | temp_error | unreachable | File |
| AGRANT | New attachment URL including admin or emergency | W AR | legacy | allow | check | temp_error | temp_error | unreachable | File |
| SGRANT | New file Send URL, consume a use | W SR | legacy | allow | check | temp_error | temp_error | unreachable | Send |
| ABYTES | Existing scoped attachment token at app | AR (Q or V) | legacy | allow | check | temp_error | temp_error | unreachable | File |
| SBYTES | Existing scoped Send token at app | SR (Q or V) | legacy | allow | check | temp_error | temp_error | unreachable | File |
| ADEL | Attachment, hard cipher, vault purge or organization cascade | W AW | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| SDEL | Delete file Send or Send of unresolved type | W SW | legacy | allow | check | temp_error | temp_error | unreachable | Action |
| USERDEL | Delete account including both cascades | W AW SW | legacy | allow | check | temp_error | temp_error | unreachable | Action |

### Delivery, jobs and service endpoints

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| HUB | Authenticated upgrade, retain socket, check recipient | branch | legacy | allow | check | temp_error | temp_error | unreachable | Socket |
| ANON | Anonymous approval subscription and addressing | branch | legacy | allow | check | temp_error | temp_error | unreachable | Approval |
| LOCAL | Deliver eligible local committed hints | W H | legacy | allow | check | skip | skip | unreachable | Socket |
| BUS | Publish and receive remote hints | W B | absent | allow | check | skip | skip | unreachable | Socket |
| PUSH | Eligible origin push or incidental login registration | W L | legacy | allow | check | skip | skip | unreachable | Socket |
| NOTICE | Optional mail submission | branch | legacy | allow | check | skip | skip | unreachable | None |
| JP | Send purge | W J SW | legacy | run | check | defer | defer | unreachable | Job |
| JT | Trash purge | W J AW | legacy | run | check | defer | defer | unreachable | Job |
| JM | Incomplete two-factor warning, then retire record | W J M | legacy | run | check | defer | defer | unreachable | Job |
| JA | Due emergency approval, optional notices | W J | legacy | run | check | defer | defer | unreachable | Job |
| JR | Eligible emergency reminder after timeouts | branch | legacy | run | check | defer | defer | unreachable | Job |
| JC | Expired SQL state or event retention | W J | legacy | run | check | defer | defer | unreachable | Job |
| ALIVE | Existing public database-backed health routes | Q | legacy | allow | check | temp_error | temp_error | unreachable | Probe |
| LIVE | Private process liveness | 0 | absent | allow | allow | allow | allow | unreachable | Probe |
| READY | Private readiness by capability | report | absent | report | report | report | report | unreachable | Probe |
| INFO | Public metadata, preflight and static protocol answers | 0 | legacy | allow | check | temp_error | temp_error | unreachable | Web |
| WEB | Static web vault, CSS and supporting assets | X | legacy | allow | check | temp_error | temp_error | unreachable | Web |
| ICON | External redirect or internal cached lookup and fill | branch | legacy | allow | check | temp_error | temp_error | unreachable | Web |
| BREACH | Authorized breach lookup or configured manual response | branch | legacy | allow | check | temp_error | temp_error | unreachable | Action |

## Branch rules and acknowledgements

Each branch replaces the whole requirements field. The last column applies to **each** missing listed key. Keys are scoped to the selected operation. A conditional branch never relaxes policy because its provider failed.

### Login and account branches

For LOGIN, DEVICE and SSO use two facts at the selected step.

- **Factor** means a required second proof, including a prompt, remembered trust or recovery. An unknown requirement yields `temp_error`. Existing-account SSO applies local MFA. No additional factor for an explicitly permitted factor-free path. PASSKEY always needs user verification. PERSONAL uses its own proof.
- **Mail** means issuing a session for a new device when `REQUIRE_DEVICE_EMAIL` is set, or completing SSO with a changed provider address and mail enabled. Do not require a later issuance notice just to prompt. If required device mail is misconfigured, M fails. Optional new-device notices, automatic verification resends on a rejected login and recovery warnings use NOTICE. A separate request to issue an email factor uses `MFA.issue`. See `src/api/identity.rs:364-398,487-510,560-579,678-732,836-855,1031-1054,1123-1132`.

| Branch ID | Selector | Keys | On loss |
| --- | --- | --- | --- |
| CHAL.passkey | Passkey assertion options | W F | temp_error |
| CHAL.sso | SSO prevalidation | W P | temp_error |
| LOGIN.plain | Neither factor nor mail | W | temp_error |
| LOGIN.factor | Factor only | W F | temp_error |
| LOGIN.mail | Mail only | W M | temp_error |
| LOGIN.both | Factor and mail | W F M | temp_error |
| DEVICE.plain | Neither factor nor mail | W | temp_error |
| DEVICE.factor | Factor only | W F | temp_error |
| DEVICE.mail | Mail only | W M | temp_error |
| DEVICE.both | Factor and mail | W F M | temp_error |
| PASSKEY.normal | No required device mail | W F | temp_error |
| PASSKEY.mail | Required device mail | W F M | temp_error |
| PERSONAL.normal | No required device mail | W | temp_error |
| PERSONAL.mail | Required device mail | W M | temp_error |
| SSO.plain | Neither factor nor mail | W P | temp_error |
| SSO.factor | Factor only | W P F | temp_error |
| SSO.mail | Mail only | W P M | temp_error |
| SSO.both | Factor and mail | W P F M | temp_error |
| MFA.issue | Send email login code | W F M | temp_error |
| MFA.prove | All other prompts or checks, including a previously issued email code | W F | temp_error |
| REGISTER.mail | Mail-enabled verification request with signup verification, or mail-enabled initial password or JIT completion | W M | temp_error |
| REGISTER.enroll | Registration finish with mandatory factor activation | W F | temp_error |
| REGISTER.local | All other registration paths, including finish with only optional welcome mail | W | temp_error |
| MAIL.send | Mail-enabled address change token, verification, deletion link, hint or protected OTP request | W M | temp_error |
| MAIL.local | Intentionally local address token or displayed hint with mail disabled | W | temp_error |
| PROOF.verify | Protected OTP validation or passkey options with either proof method | W F | temp_error |
| PROOF.password | Other protected lookups with password, including standalone password check | W | temp_error |
| FACTOR.issue | Send enrollment email code | W F M | temp_error |
| FACTOR.verify | All other challenge generation, activation, credential creation or update, or credential deletion with protected OTP | W F | temp_error |
| FACTOR.remove | Disable or delete with independently valid management token or password | W | temp_error |
| RELAY.remote | Enabled push registration on a push device with nonempty token, or enabled clear with stored relay ID | W L | temp_error |
| RELAY.local | All other accepted registration or clearing paths, including a configured no-op | W | temp_error |

### Protected-proof compositions

Some actions of these operations accept a password **or** a one-time code (`PasswordOrOtpData`, `src/api/mod.rs:57-82`). The operation alone doesn't list `F`, so name the proof in every decision. `rule.effect` then combines the requirements. Other actions of the same operations need no such proof, which has to be an explicit choice. If the proof can't be determined, use `PROOF.unresolved`, which yields `temp_error`. A failed step refuses the operation wherever it is in the order.

| Operation | Protected actions | Password | One-time code | Without this proof |
| --- | --- | --- | --- | --- |
| ACCOUNT | Session reset, personal API key rotation | ACCOUNT + PROOF.password | ACCOUNT + PROOF.verify | Profile, device and other changes |
| ORG.local | Enrollment in password reset, organization API key rotation | ORG.local + PROOF.password | ORG.local + PROOF.verify | Withdrawal from password reset, other organization changes |
| ADEL | Organization deletion, personal or organization vault purge | ADEL + PROOF.password | ADEL + PROOF.verify | Deletion of an attachment or item |
| USERDEL | Deletion of the own account | USERDEL + PROOF.password | USERDEL + PROOF.verify | Deletion by an admin or with a mailed link |

### Access, jobs and auxiliary branches

In this table **enabled** mail is a configuration fact. An outage still selects the mail-enabled branch. For INVITE choose the mixed case first. For a batch needing invitation delivery, one possible account cascade requires the full cleanup set.

| Branch ID | Selector | Keys | On loss |
| --- | --- | --- | --- |
| ORG.mail | Mail enabled and reinvite, accept or confirm, including bulk variants | W M | temp_error |
| ORG.local | Every other ORG action, including revoke, leave, demote, remove and policy enforcement | W | temp_error |
| INVITE.mixed | Directory import combines access removal with mailed invitations, under the post-commit rule below | W | temp_error |
| INVITE.cleanup | Mailed invitation with possible new-user deletion on failure | W M AW SW | temp_error |
| INVITE.mail | Mailed invitation with account cascade excluded through commit | W M | temp_error |
| INVITE.local | No mailed invitations, including directory revocation or overwrite alone | W | temp_error |
| EMERGENCY.reject | Reject initiated or approved recovery, with or without mail | W | temp_error |
| EMERGENCY.mail | Mail enabled and invite, reinvite, accept, confirm, initiate or approve | W M | temp_error |
| EMERGENCY.local | Edit, remove, takeover password change, or any remaining non-mail transition except rejection | W | temp_error |
| ADMIN.mail | Mail-enabled invite, resend or SMTP test | W M | temp_error |
| ADMIN.local | All other ADMIN actions, including disable, deauthorize, remove factor or unlink | W | temp_error |
| RECIPIENT.issue | Send recipient needs a fresh email code issued | W M | temp_error |
| RECIPIENT.check | Other Send token paths, including password, checking an existing code or waiting within resend suppression | W | temp_error |
| JR.mail | Reminder job with mail enabled | W J M | defer |
| JR.local | Reminder date handling with mail intentionally disabled | W J | defer |
| NOTICE.request | Optional notice from a request | W M | skip |
| NOTICE.worker | Optional notice from a worker with current claim | W J M | skip |
| HUB.open | New authenticated upgrade | Q H | temp_error |
| HUB.keep | Existing authenticated transport | 0 | Use socket rule |
| ANON.open | New anonymous upgrade | Q H | temp_error |
| ANON.keep | Existing anonymous transport | 0 | Use socket rule |
| ICON.redirect | External handler, X checks redirect configuration | X | temp_error |
| ICON.read | Internal hit or definitive local miss without cache changes, X checks cache read | X | temp_error |
| ICON.fill | Any internal fetch, fill or removal, X checks the selected fetch and cache operations | X | temp_error |
| BREACH.remote | HIBP API key configured | Q X | temp_error |
| BREACH.manual | No HIBP key configured | Q | temp_error |

### Mail and access reduction

**An action removing or denying access never waits for notification mail.** Commit rejection under W, then evaluate `NOTICE.request`. In S rejection persists before awaited mail can fail, whereas JA updates a still-initiated request before best-effort notices (`src/api/core/emergency_access.rs:546-578,808-880`). Making rejection depend on M would leave an unwanted request eligible for approval. Serialize the two transitions. A committed rejection must defeat a later timeout check, including one based on an earlier scan. JA remains runnable, with notices evaluated as `NOTICE.worker`.

Mail audit for the target (the citations establish the current paths).

- **Directory and organization.** Directory imports can revoke, overwrite membership or replace group access as well as invite (`src/api/core/public.rs:63-180`). For `INVITE.mixed` require DB-06 to commit coherent SQL changes with new invitations pending, never auto-accepted because of mail failure. Send only as post-commit notices, with detectable undelivered invitations and no account deletion on delivery failure. This needs a change from S. For ordinary invitations retain cleanup fences (`src/api/core/organizations.rs:1357-1443`). Reinvitation, acceptance and confirmation may require M. Policy removals only notify (`src/api/core/mod.rs:269-296`, `src/api/core/organizations.rs:1541-1548,1591-1613,1768-1780,2796-2804,2880-2888`).
- **Account and admin.** ACCOUNT has no required mail. Password, stamp, trust and address confirmation remain independent of transport. Mailing a deletion link requires M, using one does not. Registration verification, initial password welcome, email changes, hints, protected code issuance, admin invitations and SMTP tests have separate selectors above (`src/api/identity.rs:1191-1236`, `src/api/core/accounts.rs:682-695,828-851,2024-2054,2101-2109,2128-2143,2180-2257,2283-2315`, `src/api/core/two_factor/protected_actions.rs:64-95`, `src/api/admin.rs:312-351,482-581`).
- **Proof and delivery.** Enrollment and login code issuance, mandatory session notices and fresh Send codes gate new access. Removing factors, clearing remembered trust and revoking memberships need no delivery. A login that also issues a new session must still meet its own issuance gates. Incomplete-login warnings and mailed reminders defer independently of timeouts (`src/api/core/two_factor/email.rs:144-159,198-222`, `src/api/core/two_factor/mod.rs:125-215,223-269`, `src/auth/send.rs:118-153`, `src/api/core/emergency_access.rs:273-285,314-327,385-388,441-444,493-501,537-540,882-968`).
- **One exception.** RECOVER changes another user's credentials and can replace access even when it also revokes sessions. Keep mandatory advance notice as an explicit safeguard. Failed submission blocks the reset (`src/api/core/organizations.rs:3792-3816`). Administrative deauthorization remains available separately.

### Login, sessions and effects

- **IdP loss preserves permitted native use.** P applies to SSO prevalidation (proposed early gate), START, SSO and FEDERATED. CALLBACK records an already returned result without another exchange. It grants no session. REFRESH includes `SSO_AUTH_ONLY_NOT_SESSION` where still permitted. FEDERATED covers both provider refresh and the no-refresh-token userinfo path. No substitution across methods or session types. Existing valid access tokens require current local authorization, no live IdP call unless policy requires one. Preserve SSO-only restrictions. The current password and WebAuthn guard is not a blanket API-key prohibition (`src/api/identity.rs:66-115,769-791`, `src/auth.rs:1582-1596`).
- **Missing required MFA blocks that login.** Resolve F for every required proof, including challenge production, state consumption and verification. Password, approval and existing-account SSO compose with MFA when required. A working challenge with no answer yet prompts. A missing verifier, unknown policy, unavailable consumption state or unavailable required mail gives `temp_error`. A verified wrong answer follows ordinary protocol rejection. None of these outcomes issues a session. Another explicitly permitted factor can be chosen and checked independently. Never infer that one was satisfied. TOTP needs trusted time and shared replay state, WebAuthn the right origin and challenge, Duo its context and external service, YubiKey its verifier. Remember and recovery require current device or recovery state and their own policy checks. Keep the distinct API-key and passkey semantics in [IAM-01](IAM-01-authentication-state.md#who-issues-what). REGISTER needs F for mandatory factor enrollment, including email activation. The current handler ignores activation failure (`src/api/core/accounts.rs:682-694`, IAM-04).
- Preserve account-existence protections on mail requests. Never convert an outage into disabled-mail behavior. Reconcile ambiguous submissions separately, with no exactly-once promise.
- A successful login needs the selected proof, policy, replay checks, session persistence where applicable and current signing identity. No client token before success. W on ORGKEY, CHAL, non-OTP RECIPIENT, admin login and AGRANT is an **issuance fence** even when the handler writes no SQL. W also fences external submissions and operational admin actions. Distinguish a genuine rejection from uncertainty after a provider may have consumed a code or rotated a token.
- **Bus loss permits durable writes.** SQL and the selected file copies decide durability. B only gates BUS. Neither B, H nor L gates an edit or normal session. Send eligible hints after commit, at most one eligible push from the origin, no subscriber push or republish. Suppress echoes and enforce actor exclusions. L applies to RELAY only on branches contacting the relay. Confirm both required effects before reporting registration success. PUSH as an optional login action must not undo authentication. A queue failure, gap or failed relay never rolls back data.

### Database, files and jobs

- Read complete current data. Apply the same tests to the request guard and later queries. Revalidate permissions, security stamp, expected versions and conflict predicates through commit. Commit related data, events required for success and affected revisions together. A shared compound edit must satisfy both classes. Rotation is all old or all new including concurrent edits. Subsequent authorization reflects revocation regardless of hints. No claim of erasing offline copies.
- SQL metadata alone can remain available during file loss. Require proven namespace separation. Otherwise take the union of affected fences. No exemption for a hard cascade based on a preliminary empty list. For INVITE use the cleanup branch whenever delivery failure could delete a newly created user. Use the mail branch only when that cascade is excluded through commit. ADMIN and organization deletions use the cascade rows. Only a transactionally proven text Send can take SEND instead of SDEL. Keep both scheduled purges fenced by their respective namespace even for an apparently empty scan.
- Reserve acknowledges only quota, metadata and a location. For upload, check U (usable scratch, permissions, capacity and request limits), lock the intended version, verify matching readable bytes **after** writing, and acknowledge only with durable copies and committed completion. AR/SR on upload test readability of the namespace before starting and the new version before success. A version need not exist before upload. Include Delete for replacement and mismatch cleanup. Withdraw new access at deletion commit, then remove bytes or record detectable pending cleanup with rollback-safe versions. No success for a partial transfer, silent overwrite or dangling reference.
- Check current access, validity and exact version before a grant. Count text access or a file Send grant conditionally on one history, at most one last use. A granted URL promises scoped permission only. Existing application Bytes require AR or SR and either Q or V. Under Q verify the signed scope and expiry and read a trusted, unambiguous mapping from that grant to the completed version on the writer. A current filename alone cannot establish this after replacement. Without Q require V. Neither proof overrides a confirmed mismatch or revocation. Missing both gives `temp_error`. Choose V independently before SQL lookup, never as a fallback after a required mapping query fails. Current tokens identify the cipher or Send and file with a validity window, without a version (`src/auth.rs:438-461,580-588`). FIL-03 owns the durable mapping and immutable versions. FIL-05 with IAM-04 owns any compatible grant or token change and old-grant handling. Do not assume V from today's tokens. **Direct presigned fetches bypass the application** and can outlive all five server states until storage enforcement or expiry. They are outside ABYTES/SBYTES. FIL-05 must measure that exposure separately.
- J at claim means ability to commit a unique claim. Only a committed claim permits work. Use database time for due checks, renewals and generation fences. Stop at the earlier of the authority boundary and last successful renewal plus the C5 stop interval, also immediately on known claim loss. Use [J0–J5](FND-02-service-objectives.md#job-takeover) for C5 renewal, lease and takeover, authority-change invalidation, lag and catch-up. Poll independently of B. No claims with opt-out, empty schedule or inactive feature. After an outage coalesce cleanup, evaluate deadlines before reminders and recheck status at use. On `defer` re-evaluate when eligible without unconditional replay.
- LIVE reports only a functioning process. READY returns a private capability vector, all public/worker bits false in I/R. Keep ingress away from ineligible operations and recheck at the app even on direct connections. ALIVE stays a database check. Keep public preflights and error rendering behind the fence. X on WEB checks the requested asset or renderer. ICON redirects need valid configured routing, cache hits a valid unexpired entry. An isolated icon cache uses X even when W fails. No shared vault data or authority-bearing state may be written through it. X on BREACH applies only to configured network lookup. Do not convert a provider outage into a clean result.

## Route index

**Source inventory.** At the pinned revision there are 323 Rocket method declarations under `src/api/` (106 GET, 2 HEAD, 136 POST, 54 PUT, 25 DELETE). This counts mutually exclusive variants, debug and test builds, not simultaneously reachable endpoints. Mounts below the configured prefix are in `src/main.rs:564-590`, core registration in `src/api/core/mod.rs:38-66`. Use the selected handler after ranking, including aliases. Classify HEAD falling through to a GET by the GET's full effects even if there is no body. OPTIONS and catchers inherit global fences (INFO for preflight, originating decision for errors, including the admin login catcher). The response fairing currently sets OPTIONS to success (`src/util.rs:174-196`). It must not erase a fence.

To audit, list each method attribute in the file, check its function in `routes![]` and look up the **attribute's starting line** below. Ranges cover every such declaration between their endpoints, inclusive. Paths are relative to `src/api/`. Numbers are source references, never stable operation IDs.

| File | Declarations | Line to row |
| --- | ---: | --- |
| `identity.rs` | 11 | 60 TOKEN, 1153–1158 PRE, 1191 REGISTER, 1240 PRE, 1259 REGISTER, 1345–1355 CHAL, 1369–1377 CALLBACK, 1471 START |
| `core/accounts.rs` | 47 | 747–762 REGISTER, 862 READ, 874–900 ACCOUNT, 920–946 READ, 977–1199 ACCOUNT, 1499 READ, 1672–1908 ROTATE, 1974–1986 ACCOUNT, 2010 MAIL, 2076 ACCOUNT, 2128 MAIL, 2150 ACCOUNT, 2180 MAIL, 2209–2246 USERDEL, 2265 SYNC, 2277 MAIL, 2377–2409 PROOF, 2414 ACCOUNT, 2419 PRE, 2471 READ, 2484–2509 ACCOUNT, 2531 READ, 2545–2589 RELAY, 2610 ACCOUNT, 2636 INFO, 2656 REQUEST, 2701 POLL, 2720 REQUEST, 2780–2810 POLL |
| `core/webauthn_login.rs` | 6 | 241 READ, 256–296 PROOF, 318–395 FACTOR |
| `core/two_factor/mod.rs` | 3 | 86 READ, 104 PROOF, 282 READ |
| `core/two_factor/authenticator.rs` | 4 | 21 PROOF, 51–179 FACTOR |
| `core/two_factor/duo.rs` | 4 | 43 PROOF, 107–148 FACTOR |
| `core/two_factor/email.rs` | 5 | 47 MFA, 165 PROOF, 198–264 FACTOR |
| `core/two_factor/protected_actions.rs` | 2 | 64 MAIL, 105 PROOF |
| `core/two_factor/webauthn.rs` | 6 | 133 PROOF, 157–361 FACTOR |
| `core/two_factor/yubikey.rs` | 4 | 119 PROOF, 148–206 FACTOR |
| `core/mod.rs` | 8 | 79 READ, 116–142 ACCOUNT, 152 BREACH, 187 ALIVE, 192–202 INFO |
| `core/folders.rs` | 7 | 18–30 READ, 47–97 EDIT |
| `core/ciphers.rs` | 62 | 127 SYNC, 196–225 READ, 463–525 ITEM, 922 IMPORT, 1004–1101 ITEM, 1163–1515 SHARED, 1724–1734 AGRANT, 1836 ARES, 2026–2101 AUP, 2114–2181 ADEL, 2195–2202 ITEM, 2216–2248 ADEL, 2259 COMPOUND, 2270–2289 ADEL, 2308 COMPOUND, 2327–2332 ITEM, 2337–2439 COMPOUND, 2458–2498 ADEL, 2524 ITEM, 2529 COMPOUND, 2539 ITEM, 2544 COMPOUND |
| `core/organizations.rs` | 72 | 208 ORG, 242 ADEL, 264 ORG, 291 READ, 303 ORG, 350–427 READ, 544–864 ORG, 896–1078 READ, 1112 INFO, 1135 READ, 1176 ORG, 1333 INVITE, 1462–1702 ORG, 1796–1814 READ, 1850–1989 ORG, 2055 READ, 2202 IMPORT, 2416–2531 SHARED, 2543–2561 READ, 2592 INFO, 2603–2618 READ, 2686 ORG, 2892 INFO, 2920–2930 READ, 2945–3114 ORG, 3280–3285 READ, 3361–3404 ORG, 3506 READ, 3527–3568 ORG, 3590–3712 READ, 3719 RECOVER, 3855 READ, 3917 ORG, 3991 READ, 4016 ORG, 4037 READ, 4144 ORG, 4200 READ, 4265 PROOF, 4275 ORG |
| `core/public.rs` | 1 | 53 INVITE |
| `core/emergency_access.rs` | 19 | 53 CONTACT, 74 VIEW, 93 CONTACT, 120–546 EMERGENCY, 583 VIEW, 625 AGRANT, 661 VIEW, 705 EMERGENCY, 764 VIEW |
| `core/events.rs` | 5 | 45–143 READ, 210 EVENTS |
| `core/sends.rs` | 11 | 213–225 READ, 234 SEND, 264 SRES, 336 SUP, 418 ACCESS, 449 SGRANT, 522 SBYTES, 532 SEND, 624 REMOVE, 645 SEND |
| `admin.rs` | 28 | 100 INFO, 184 ADMIN, 288–293 ADMINREAD, 312–353 ADMIN, 359–441 ADMINREAD, 450 USERDEL, 482–634 ADMIN, 639 ADMINREAD, 659 ADEL, 805–883 ADMINREAD, 888–897 CONFIG, 905 BACKUP |
| `web.rs` | 12 | 82–223 WEB, 228 ABYTES, 241–246 ALIVE, 258–326 WEB |
| `icons.rs` | 2 | 86–112 ICON |
| `notifications.rs` | 2 | 136 HUB, 172 ANON |
| `test_seeder.rs` | 2 | 106–125 TEST |

**Dispatch within a handler** (these four labels are selectors, not extra rows).

- TOKEN is `POST /identity/connect/token`. Use LOGIN or DEVICE for `password` by presence of an auth request, PASSKEY for `webauthn`, PERSONAL or ORGKEY for `client_credentials` by scope, SSO for `authorization_code`, REFRESH or FEDERATED for `refresh_token` by verified method and policy, RECIPIENT for `send_access`. Include MFA when evaluating a login challenge. Invalid grant types keep normal validation (`identity.rs:60-154,404-518,769-791`, `src/auth.rs:1556-1597`).
- ITEM uses SHARED for organization items or sharing, otherwise COMPOUND for coupled changes beyond the item and its revision (including attachment keys, folder or favorite), otherwise EDIT. For multi-item SHARED also require COMPOUND. Hard deletes always take ADEL. POST delete and DELETE are hard, PUT delete is soft, including bulk/admin variants (`core/ciphers.rs:708-769,2174-2325,2578-2600`).
- ACCESS selects TEXT or META by persisted Send type. REMOVE selects SEND only for proven text, SDEL otherwise (`core/sends.rs:418-446,624-643`, `src/db/models/send.rs:293-307`).

**Background work.** The scheduler source is `src/main.rs:654-763`. Apply [JOB-01 jobs](JOB-01-schedule-inventory.md#the-jobs) including its registration and due predicates. JP = 1 `purge_sends`, JT = 2 `purge_trashed_ciphers`, JM = 3 `send_incomplete_2fa_notifications`, JA = 4 `emergency_request_timeout_job`, JR = 5 `emergency_notification_reminder_job`. JC covers 6 `purge_auth_requests`, 7 `purge_duo_contexts`, 8 `event_cleanup_job`, 9 `SsoAuth::delete_expired` and 10 `SendOTP::delete_expired`, each with its own claim. Context cleanup needs neither live IdP nor file access.

Local dispatch, socket timers and spawned push/mail use LOCAL, HUB/ANON, PUSH and NOTICE (`notifications.rs:203-251,342-370`, `push.rs:195-265,311-345`, `identity.rs:678-703`). BUS is future cross-process work. SQLite signal backup follows BACKUP (`src/main.rs:599-617`). Shutdown and startup housekeeping are lifecycle controls, outside the request scheduler. Shutdown remains possible while fenced. Bootstrap migrations and credential conversions follow DB-02/03 under exclusive authority before HA admission, never a passive-site job ([FND-05 startup order](FND-05-provider-rules.md#startup-order)).

## Reads with effects

**Verified source**, including failure branches. References below start at `src/`, with `core/` short for `src/api/core/` and `tf/` for its `two_factor/` directory. The inventory counts application state, credentials, caches, subscriptions, throttling and external actions. Ordinary logging, pooled-connection bookkeeping and request-local allocations are common infrastructure. A bodyless response is no evidence of a side-effect-free handler.

### Durable state and token flows

| Read or check | Effect and source |
| --- | --- |
| GET `/identity/connect/authorize` | Discovery/client cache, save flow state and cookie hash, set binding cookie. `api/identity.rs:1471-1504`, `sso.rs:187-214`, `sso_client.rs:190-221`. |
| GET `/identity/connect/oidc-signin`, both ranked handlers | `oidcsignin` and `oidcsignin_error` clear binding and save code/error with new `updated_at`. `api/identity.rs:1369-1428`. |
| GET `/api/emergency-access/trusted` **and** GET `/api/emergency-access/<emer_id>` | Both call the same grantee serializer. A missing email lookup can remove pending invitations across grantors and bump their revisions. Detail expects a value after cleanup. `core/emergency_access.rs:53-65,93-105`, `db/models/emergency_access.rs:89-102,256-271`. DB-01 lists the first. The reverse list uses a different serializer (`core/emergency_access.rs:74-85`). IAM-04 should distinguish lookup failure and remove cleanup from reads before reclassification. |
| POST `/identity/connect/token` password, approved device, passkey, personal key | Possible hash upgrade, resend counters and mail, new device even before completion, approval consumption, passkey counter/last challenge/time, device save with activity, login events, possible push registration and new-device mail. `api/identity.rs:134-152,481-518,523-608,678-732,834-855,915-930`, `core/webauthn_login.rs:196-225`, `db/models/webauthn_credential.rs:172-191`. Organization credentials instead sign without a device or SQL write (`api/identity.rs:769-791,886-912`). |
| Same POST, MFA prompt, verification, remember and recovery | Even a prompt can create incomplete-login, WebAuthn or Duo state. Success or failure can change counters, challenge rows, remembered trust, recovery code, membership, audit or mail. `api/identity.rs:933-1067,1073-1132`, `db/models/two_factor_incomplete.rs:32-74`, `tf/mod.rs:139-218`, `tf/authenticator.rs:119-150`, `tf/email.rs:282-320`, `tf/webauthn.rs:441-518`, `tf/duo_oidc.rs:316-339,375-408,431-475`, `tf/yubikey.rs:105-117`. |
| Same POST, authorization code | Exchange/cache proof, save or delete flow, possibly create/update user, link identity, run MFA and issue session. `api/identity.rs:202-400`, `sso.rs:248-343`. |
| Same POST, refresh | First device upsert advances activity before user lookup. Possible IdP exchange, local cache and provider rotation. Second upsert before return. `auth.rs:1556-1597`, `api/identity.rs:159-197`, `db/models/device.rs:227-256`, `sso.rs:434-477`, `sso_client.rs:30-37`. |
| Same POST, `send_access` | Checks limit, may save and mail an OTP, attempt cleanup or consume it conditionally. Signs access without counting. `api/identity.rs:115-130`, `auth/send.rs:71-172`, `db/models/send.rs:465-482`. |
| POST `/api/sends/access` and `/api/sends/access/file/<file_id>` | TEXT and SGRANT touch owner revision before conditional count and Send revision, then owner revision again on success. META updates owner revision without counting. All notify, counted paths may log events. File grant signs after count. `core/sends.rs:418-520`, `db/models/send.rs:246-275,309-312`, `core/events.rs:405-435`. Owner GETs only serialize (`core/sends.rs:213-232`). |
| POST `/api/accounts/verify-password` | Can upgrade the stored password hash and iterations and advance user `updated_at`. `core/accounts.rs:2377-2389`, `db/models/user.rs:481-505`. |
| POST `/api/accounts/api-key` and `/api/organizations/<org_id>/api-key` | Protected proof plus lazy creation on first retrieval, user save or organization key row. Explicit rotations also write. `core/accounts.rs:2391-2417`, `db/models/user.rs:452-458`, `core/organizations.rs:4228-4283`. |
| POST `/api/two-factor/get-` followed by `authenticator`, `duo`, `email`, `recover`, `webauthn` or `yubikey` | All run protected proof. Provider lookups also sign verification tokens. Authenticator can generate a candidate secret. Recovery reads the existing code. `tf/authenticator.rs:21-41`, `tf/duo.rs:43-78`, `tf/email.rs:165-186`, `tf/mod.rs:104-120`, `tf/webauthn.rs:133-155`, `tf/yubikey.rs:119-146`. |
| POST `/api/webauthn/attestation-options` and `/api/webauthn/assertion-options` | Protected proof before signed enrollment or update state. `core/webauthn_login.rs:137-149,256-304`. |
| POST `/api/accounts/verify-otp` and the shared proof for API key, factor and passkey lookups above | Direct OTP check can persist a failed attempt or delete on expiry or success. Shared `PasswordOrOtpData::validate` can do this **or** persist a hash upgrade. `tf/protected_actions.rs:105-149`, `api/mod.rs:64-81`, `db/models/user.rs:481-505`. Already-mutating users include stamp reset, account/organization delete, both purges, reset enrollment and credential deletion (`core/accounts.rs:1991,2251`, `core/organizations.rs:256,4173`, `core/ciphers.rs:2474,2508`, `core/webauthn_login.rs:404`). |
| POST `/api/two-factor/get-webauthn-challenge`, `send-email-login`, `send-email` under the same prefix and `/api/accounts/request-otp` | Store registration challenge, update email factor or save verification challenge, replace protected action, send codes as applicable. `tf/webauthn.rs:157-183`, `tf/email.rs:47-159,198-222`, `tf/protected_actions.rs:64-95`. |

### Grants, external and process-local effects

| Read or check | Effect and source |
| --- | --- |
| GET `/identity/accounts/webauthn/assertion-options`, `/identity/sso/prevalidate` | Sign challenge or prevalidation token. Passkey options also rate-limit. No SQL challenge insert here. `api/identity.rs:1345-1365`, `core/webauthn_login.rs:161-178`, `sso.rs:119-131`. |
| GET `get_attachment`, `get_attachment_admin`, `get_emergency_access_attachment` | Mint a local JWT or presign a read. Ordinary cipher/sync JSON carries a legacy unsigned path. `core/ciphers.rs:1724-1779`, `core/emergency_access.rs:625-658`, `db/models/attachment.rs:57-85`. Existing local GETs open bytes without SQL or a new count (`api/web.rs:228-238`, `core/sends.rs:522-530`). |
| POST `register_verification_email`, `post_verify_email`, `post_delete_recover`, `password_hint`, admin `resend_user_invite` and `test_smtp` | Can sign, send or resend without saving an account. `api/identity.rs:1191-1238`, `core/accounts.rs:2128-2143,2180-2201,2277-2318`, `api/admin.rs:342-351,557-581`. |
| POST both prelogin routes and GET approval `response` | Local rate-limit counters, no consumption of the approval. `api/identity.rs:1153-1161`, `core/accounts.rs:2343-2368,2780-2801`. Other limiter call sites are login grants, Send access token requests, registration, email login, hint, delete recovery, push clear, approval creation and admin login (`api/identity.rs:116,212,415,531,777,1198,1261,1351`, `tf/email.rs:56`, `core/accounts.rs:2182,2281,2567,2663`, `api/admin.rs:194`, `ratelimit.rs:12-67`). |
| GET organization `public-key` and legacy `keys` | Fake SSO organization can lazily generate a process-local public key. No organization row. `core/organizations.rs:3666-3715`. Policy fallback similarly constructs a value without saving it (`core/organizations.rs:2592-2637`). |
| GET `/admin/logout`, guarded admin reads and GET `/admin/diagnostics` | Logout removes cookie. Invalid admin JWT can also remove it on **every** AdminToken route, including root, users, overviews and all three diagnostics handlers. Login POST sets it. Diagnostics probes DNS, HTTP, release and time services and caches release information. `api/admin.rs:184-220,288-295,353-378,429-447,639-641,675-751,805-886,925-952`. |
| GET `/api/hibp/breach`, `/icons/<host>/icon.png`, `/css/vaultwarden.css` | Configured breach lookup sends an external request. Internal icon handler can fetch, retain cookies, write positive or negative cache and delete an expired miss marker. External handler redirects. CSS fills memory cache. `core/mod.rs:152-184`, `api/icons.rs:31-38,86-166,195-215,376-403,528-540,599-626`, `api/web.rs:76-146`. |
| GET both notification hubs | Upgrade allocates per-process subscriptions, queues and anonymous address counts, releases on drop and maintains heartbeat state. `api/notifications.rs:78-195,203-251,590-605`. |

**Negative checks.** Ordinary `Headers` reads device, account and stamp exceptions without saving last activity (`auth.rs:697-730`). Device listings read stored activity (`core/accounts.rs:2471-2481,2531-2537`, `db/models/device.rs:75-83,278-293`). Activity can also move on trust changes, key updates and push registration (`core/accounts.rs:2484-2517,2610-2632`, `api/push.rs:87-135`). Sync, revision, bulk public-key POST, emergency view and takeover-material POSTs have no corresponding save (`core/ciphers.rs:127-194`, `core/accounts.rs:2265-2269`, `core/organizations.rs:2055-2093`, `core/emergency_access.rs:583-618,661-699`). The password takeover is a distinct write. Do not promote all guarded reads to W.

## Client evidence

Use the pinned cohorts separately. [NET-01 client timing evidence](NET-01-client-proxy-requirements.md#client-timing-evidence) traces source. [IAM-01 client behavior](IAM-01-authentication-state.md#what-clients-do-with-it) executes web 2026.11.5, including simulated failures, and traces later non-web tags. They agree on the main error paths. These are the bounds of the evidence, not a guarantee about other clients or versions.

| Client key | Effect of the outcome |
| --- | --- |
| Login | Executed web prelogin connection failure leaves the login page open if already loaded. CLI API-key errors return to the caller (NET-01). A real login MFA challenge can itself contain `invalid_grant` and provider data (`src/api/identity.rs:1073-1084`). Do not reuse that prompt for dependency loss. Exact recovery UI by login method is unverified. |
| Refresh | 400 `invalid_grant` requests logout across cohorts. Refresh 401/403 also logs out Android and iOS. Shared JavaScript surfaces those as errors on this path. 5xx or connection loss does not request logout on these paths. Native access lasts at most its remaining lifetime, nominally two hours. Clients can renew early ([IAM-01 refresh](IAM-01-authentication-state.md#refresh)). Read availability alone cannot sustain a session. |
| Sync | JavaScript retries an authenticated 401 once, possibly with the same token. A final 401 or 403 requests logout. Mobile can refresh and retry once on 401. A second 401 is an error unless refresh itself ended the session. 5xx or network errors fail the attempt without logout. iOS can skip a failed revision check and offers retry after sync failure. Changed security stamp or a negative revision on relevant clients can also end a session. Never fabricate either. |
| Action | Same authenticated API error rules where those clients use that path. IAM-01 traces clearing synced data and keys on logout in extension, desktop and CLI, and clearing data even on Android soft logout. Do not infer an iOS erasure guarantee. Per-action retry UI is unverified. |
| Web | An already loaded, synced web tab can retain items through 503 or disconnection. Lock/reload can leave no items available, and the page itself may not load. A retained session alone proves no offline unlock. Static assets never substitute for sync. |
| File / Send | Grant and transfer are separate client actions. An old grant may remain usable. A URL error can follow a committed count. The legacy 404 fallback is noted in `src/db/models/attachment.rs:69-83`. No automatic safe retry or specific error UI established by NET-01/IAM-01. |
| Socket | For web, extension and desktop one authenticated reconnect attempt is scheduled 120–300 s after close. It can fail without another scheduled attempt. Activity may restart an idle connection. CLI uses explicit sync. Standard mobile clients use push and lifecycle triggers. No finite universal convergence inferred. |
| Approval | NET-01 finds active Android/iOS polling at 4 s and no matching authenticated reconnect timer on the anonymous JavaScript hub. Polling can recover committed state. Recovery by every requester after a missed hint remains unproved. |
| Admin / Probe / Job / None | No stock vault response expected for private checks, admin UI or background execution. Subsequent changes can become visible via sync, mail or logout. Admin UI handling of a new rejection is unverified. |

Use [N1–N5](FND-02-service-objectives.md#notification-convergence) for eligible live delivery, reconnect gaps, approval and duplicate-effect measurement. N2 proposes resubscription within 30 s and connected-client recovery within 60 s of transport return. N4 requires the first authoritative poll to succeed and proposes 60 s gap recovery. N3 remains subject to C4 and C11. The shorter alternative conflicts with the observed timer and the proposed trigger-based scope is unapproved. Never let a proxy automatically retry a mutation, including the effectful reads above. A 503 is retryable as a service condition. After dispatch, confirm authoritative state before any retry.

## Standalone control and gaps

**S is identity dispatch.** With omitted or explicit defaults, do not query new evidence, open another connection, alter guards, add a log line, start extra work or remap responses. Keep disabled routes, limits, cookies, redirects, status/body, ordering and failures. No new selector at REL-00 (`src/provider.rs:21-64`, [FND-05 extraction ownership](FND-05-provider-rules.md#extraction-ownership)). LIVE, READY and BUS do not exist in S. All other rows run their source handlers with legacy configuration and build gates. A dead process serves nothing. Use [FND-03 expectations](FND-03-standalone-baseline.md#what-is-recorded) and [NET-01 ingress contract](NET-01-client-proxy-requirements.md#ingress-contract) as the wire oracle. Below are intentional differences to keep visible until separately fixed.

| Scope | S today and evidence | Target owner |
| --- | --- | --- |
| Startup, metadata, web and health | Local key generation, pool/migrations, scheduler before credential conversions and listener (`src/main.rs:82-97`). Concurrent migrations can fail ([DB-01 startup](DB-01-consistency-boundaries.md#servers-that-start-together)). Public GET `/alive`, HEAD `/alive` and GET `/api/alive` take DbConn. Web files and now/version/config can answer without SQL (`src/api/web.rs:29-51,150-165,223-251`, `src/api/core/mod.rs:187-252`). No leadership test. | DB-02/03/07, NET-02, AVL-03/04. Keep compatible health responses, separate restart from routing. |
| Policy and admin | CFG-01 pins JSON over environment, fallback on malformed JSON, memory before failed save, delete before reset and CSS invalidation, including S3 cases (`src/config/tests.rs:166-250`, `src/config/tests/admin.rs:188-250`, `src/config/tests/s3.rs:58-123`). Admin save/reset need no SQL. A peer can retain old policy until restart ([FND-04 drills](FND-04-fault-environment.md#drills-and-findings)). Backup is SQLite only (`src/api/admin.rs:888-916`). | CFG-02 preserves behavior, CFG-05 blocks managed edits. CFG-07/09 and AVL-05 own conditional publication, activation and age. REL-04 would need its own writable CONFIG cases. |
| Guard, login, refresh, MFA | [IAM-01 outages](IAM-01-authentication-state.md#outages-that-look-like-something-else) pins guard 401, first refresh lookup/save `invalid_grant`, second save ordinary 400, direct pool failure 503, fake KDF or missing policy, and provider/mail errors that can resemble rejection. Provider refresh outages can already return 503. Some credentials can be issued with read-only SQL, notably ORGKEY. | IAM-04 distinguish absence, rejection and unavailability everywhere. IAM-02 retain method and assurance. DB-06 and IAM-04 also own unsafe signup upsert behavior on non-HA backends. |
| Session and challenge state | Separate writes can leave early devices, conflicting challenges or stale session state. Some consumption is non-atomic. A refresh can conflict with revocation, provider rotation cache is local, termination effects vary and API keys have independent lifetimes ([IAM-01 findings](IAM-01-authentication-state.md#findings)). | IAM-03 conditional state, IAM-05 concurrent refresh, revocation, hub checks and trust. NET-03 aggregate limits. |
| Reads and edits | [DB-01 findings 1–12](DB-01-consistency-boundaries.md#findings) include incomplete 200 sync, permission defaults, invitation cleanup, revisions before or after data, partial edits, imports with deferred revisions, organization grants and rotation races. Password, recovery or takeover can change sessions separately. | DB-04 coherent revisions, DB-05 rotation, DB-06 compound and bulk changes. Confirm wider IAM-04 and DB-05 assignments below. |
| Files, Sends and cascades | [FIL-01 ordering](FIL-01-file-operations.md#ordering) and [failure leftovers](FIL-01-file-operations.md#failure-leftovers) show reservation before bytes, attachment notification at reserve, grants for missing or short objects, replacement under old grants, counted access before signing, opposite delete orderings and rollback gaps. Legacy attachment share deletes before uploading (`src/api/core/ciphers.rs:2101-2112`). Invitation mail failure can enter account deletion (`src/api/core/organizations.rs:1420-1443`, `src/api/core/public.rs:122-134`). | FIL-02 shared namespace, FIL-03 lifecycle, FIL-04 reconciliation, FIL-05 old grants and recovery. DB-06 atomic cascades. NET-01 also records different reservation and multipart limits. |
| Sockets, push, mail and audit | [BUS-01 compatibility](BUS-01-notification-behavior.md#compatibility-for-bus-02-through-bus-05) records local-only maps, actor frames and client filtering. FND-02 N5 instead proposes zero actor frames. JWT-only upgrade and anonymous subscription can survive SQL loss. Logout, audit or mail can precede failure, emergency mail can fail after save ([DB-01 findings](DB-01-consistency-boundaries.md#findings)). Relay registration can precede device save, clearing can precede unregister (`src/api/push.rs:87-162`, `src/api/core/accounts.rs:2550-2586`). | BUS-02 preserve wire behavior, BUS-03/04/05 transport, ordering and gaps. IAM-05 socket authorization, DB-06 and JOB-05 external effects. |
| Scheduled work | [JOB-01 findings](JOB-01-schedule-inventory.md#findings) and [scheduler](JOB-01-schedule-inventory.md#the-scheduler) pin local UTC scheduling, no startup catch-up, overlapping runs, duplicate/lost mail, silent cleanup failures, stale reminders, blocked connections and orphaned bytes. Registration order does not order execution. Zero poll disables scheduling. | JOB-02 preserve S, JOB-03 due identity, JOB-04 fenced claims, JOB-05 ordering and retries, JOB-06 takeover, FIL-03/04 cleanup. |

## Test vectors and hand-off

Generate a success fixture for each applicable branch, then fail each key independently and as unknown. Test boundaries on both sides and at equality, including work in flight. Use eligible jobs with valid claims unless testing claim failure. These are expected results, not drill observations. Each vector ID is prefixed by `AVL01.case.` and every cell by `AVL01.` (both omitted below). Each list has one expected outcome after `=`. Each cell is a separate fixture with the named fault and its own selector facts. Unlisted keys pass. Loss of Q implies loss of W. In D the replica was admitted. For cutoff vectors run both orders of the two deadlines and a tie.

**Snapshots** are the situations to run, separated by commas. Each starts with the standing of the replica: `admitted`, `granted` but not admitted, `ungranted` or `fenced`. Each `-` names a missing key. `peer` is a lost peer and `pull` a missed policy pull. `before`, `at` and `after` place the time against the cutoff, followed by the deadline that sets it: `expiry`, `age` or both in a `tie`. `unassured` means that A3 no longer holds. In the last two cases C follows from the policy age.

| Vector ID | Missing keys or transition | Snapshots | Expected cells |
| --- | --- | --- | --- |
| bus | B | `admitted -B` | `EDIT.D SHARED.D SYNC.D LOCAL.D PUSH.D POLL.D ABYTES.D SBYTES.D = allow`, `BUS.D = skip`, `HUB.open.D ANON.open.D HUB.keep.D = degraded`, `JC.D = run` |
| provider | P | `admitted -P` | `LOGIN.factor.D DEVICE.plain.D PASSKEY.normal.D PERSONAL.normal.D ORGKEY.D CHAL.passkey.D REFRESH.D SYNC.D CALLBACK.D = allow`, `START.D SSO.plain.D FEDERATED.D CHAL.sso.D = temp_error` |
| factor | F | `admitted -F` | `LOGIN.factor.D DEVICE.factor.D SSO.factor.D PASSKEY.normal.D MFA.prove.D = temp_error`, `LOGIN.plain.D DEVICE.plain.D SSO.plain.D PERSONAL.normal.D = allow` |
| mail | M | `admitted -M` | `LOGIN.mail.D LOGIN.both.D MFA.issue.D RECOVER.D EMERGENCY.mail.D INVITE.mail.D INVITE.cleanup.D = temp_error`, `MFA.prove.D RECIPIENT.check.D EMERGENCY.reject.D INVITE.local.D INVITE.mixed.D ACCOUNT.D = allow`, `JA.D JR.local.D = run`, `JM.D JR.mail.D = defer`, `NOTICE.request.D NOTICE.worker.D = skip` |
| session-mail | M | `admitted -M` | `DEVICE.mail.D DEVICE.both.D PASSKEY.mail.D PERSONAL.mail.D SSO.mail.D SSO.both.D = temp_error`, `DEVICE.factor.D PERSONAL.normal.D SSO.factor.D = allow` |
| account-mail | M | `admitted -M` | `REGISTER.mail.D MAIL.send.D = temp_error`, `REGISTER.local.D REGISTER.enroll.D MAIL.local.D PROOF.verify.D = allow` |
| enrollment | F | `admitted -F` | `REGISTER.enroll.D PROOF.verify.D FACTOR.verify.D = temp_error`, `REGISTER.local.D PROOF.password.D FACTOR.remove.D = allow` |
| removal | M | `admitted -M` | `ORG.local.D FACTOR.remove.D ADMIN.local.D USERDEL.D EMERGENCY.local.D = allow`, `ORG.mail.D FACTOR.issue.D ADMIN.mail.D RECIPIENT.issue.D = temp_error` |
| relay | L | `admitted -L` | `RELAY.remote.D = temp_error`, `PUSH.D = skip`, `RELAY.local.D EDIT.D LOGIN.plain.D = allow` |
| blocked | W only | `admitted -W` | `SYNC.D POLL.D ABYTES.D SBYTES.D ICON.fill.D = allow`, `HUB.open.D ANON.keep.D = degraded`, `AGRANT.D SGRANT.D LOGIN.plain.D CONTACT.D PROOF.password.D META.D REFRESH.D = temp_error`, `JP.D = defer`, `PUSH.D = skip` |
| pool | Q with V | `admitted -Q, admitted -Q -W` | `ALIVE.D SYNC.D HUB.open.D ANON.open.D = temp_error`, `HUB.keep.D ANON.keep.D = degraded`, `LOCAL.D = skip`, `ABYTES.D SBYTES.D = allow` |
| binding | Q and V | `admitted -Q -V` | `ABYTES.D SBYTES.D = temp_error` |
| mapping | B and V, Q verifies the exact grant version | `admitted -B -V` | `ABYTES.D SBYTES.D = allow` |
| local-hub | H for both hubs | `admitted -H` | `HUB.open.D ANON.open.D = temp_error`, `HUB.keep.D ANON.keep.D = degraded`, `LOCAL.D = skip`, `EDIT.D = allow` |
| scratch | U | `admitted -U` | `AUP.D SUP.D = temp_error`, `ARES.D SRES.D ABYTES.D SBYTES.D = allow` |
| auxiliary | X for each tested path | `admitted -X` | `ICON.fill.D ICON.read.D ICON.redirect.D WEB.D BREACH.remote.D = temp_error`, `BREACH.manual.D SYNC.D = allow` |
| attachment-copy | AW | `admitted -AW` | `ARES.D AUP.D ADEL.D USERDEL.D INVITE.cleanup.D = temp_error`, `JT.D = defer`, `AGRANT.D ABYTES.D SRES.D SYNC.D INVITE.mail.D = allow` |
| attachment-read | AR | `admitted -AR` | `AGRANT.D ABYTES.D AUP.D = temp_error`, `ARES.D SBYTES.D = allow` |
| send-copy | SW | `admitted -SW` | `SRES.D SUP.D SDEL.D USERDEL.D = temp_error`, `JP.D = defer`, `SGRANT.D SBYTES.D ARES.D = allow` |
| combined | B, SW and SR | `admitted -B -SW -SR` | `EDIT.D META.D AGRANT.D = allow`, `SGRANT.D SBYTES.D = temp_error`, `HUB.open.D = degraded`, `JP.D = defer` |
| claim | J, including stale generation | `admitted -J` | `JP.D JT.D JM.D JA.D JR.mail.D JC.D = defer`, `NOTICE.worker.D = skip`, `EDIT.D = allow` |
| peer | Peer lost, copies and other keys intact | `admitted peer` | `EDIT.D SYNC.D = allow`, `JC.D = run` |
| before | Missed pull, just before cutoff under A3 | `admitted pull before:expiry, admitted pull before:age, admitted pull before:tie` | `SYNC.D LOGIN.plain.D EDIT.D = allow`, `JP.D = run` |
| cutoff | At cutoff, C fails | `admitted pull at:expiry, admitted pull at:age, admitted pull at:tie` | `SYNC.R LOGIN.plain.R EDIT.R = temp_error`, `JP.R = defer`, `HUB.keep.R = close` |
| after | After cutoff without re-entry, even on restart | `admitted pull after:expiry, admitted pull after:age, admitted pull after:tie, granted pull after:expiry, granted pull after:age, granted pull after:tie, ungranted pull after:expiry, ungranted pull after:age, ungranted pull after:tie` | `SYNC.R LOGIN.plain.R EDIT.R = temp_error`, `JP.R = defer`, `LIVE.R = allow` |
| superseded | Before cutoff but A3 no longer assured | `admitted before:tie unassured` | `SYNC.R = temp_error`, `JC.R = defer` |
| identity | K fails while in D, immediately enter R | `admitted -K, admitted -K -B` | `SYNC.R ADMIN.local.R ALIVE.R = temp_error`, `ANON.keep.R = close`, `JP.R = defer`, `LIVE.R = allow`, `READY.R = report` |
| isolation | A lost or T unbounded on a grant holder | `admitted -A, admitted -T, granted -A, granted -T, fenced, fenced -K -C, admitted -A -K -C, admitted -A -F -X` | `SYNC.I ABYTES.I ADMIN.local.I ALIVE.I = temp_error`, `HUB.keep.I ANON.keep.I = close`, `JP.I = defer`, `NOTICE.request.I = skip`, `LIVE.I = allow`, `READY.I = report` |
| standby | Never granted, no positive fence | `ungranted -A, ungranted -A -T` | `ALIVE.R = temp_error`, `LIVE.R = allow`, `READY.R = report`, `JC.R = defer` |
| unresolved | Peer lost, branch or proof unknown, all keys intact | `admitted peer` | `LOGIN.unresolved.D DEVICE.unresolved.D SSO.unresolved.D PASSKEY.unresolved.D PERSONAL.unresolved.D MFA.unresolved.D INVITE.unresolved.D USERDEL+PROOF.unresolved.D = temp_error`, `JR.unresolved.D = defer`, `NOTICE.unresolved.D = skip`, `USERDEL+PROOF.verify.D = allow` |
| later-code | F, needed by a step | `admitted -F` | `ACCOUNT+PROOF.verify.D USERDEL+READ+PROOF.verify.D USERDEL+PROOF.verify+READ.D ADEL+PROOF.verify.D ORG.local+PROOF.verify.D = temp_error`, `ACCOUNT+PROOF.password.D USERDEL+READ+PROOF.password.D ADEL+PROOF.password.D ORG.local+PROOF.password.D = allow` |
| later-mail | M, needed by a step | `admitted -M` | `SSO.factor+READ+MFA.issue.D SSO.factor+MFA.issue+READ.D = temp_error`, `SSO.factor+READ+MFA.prove.D USERDEL+READ+PROOF.verify.D = allow` |

Also assert that a verified bad factor keeps its normal rejection, SSO-only restrictions survive provider loss, a rejected recovery cannot be approved by a stale scan, and a superseded worker cannot resume its old claim. For both hub types a verified revocation closes the socket even during degraded delivery.

**AVL-02** owns the synchronous test-only policy under [FND-05 parallel work rules](FND-05-provider-rules.md#rel-00-parallel-work-rules). Assert zero policy consultations in S, including on outages. A policy call returning `allow` would fail this control. Run the unchanged startup, CFG-01, standalone and provider fixtures. No runtime wiring in that extraction.

**AVL-03** supplies current evidence and separate liveness and readiness. Configure HA container liveness against private LIVE and routing against private READY. Public `/alive` returns `temp_error` in I and R and would cause unnecessary restarts on a healthy standby. In S keep existing probes. Exercise pingable standby, blocked commit, lost listener, job store, storage, policy and keys. **AVL-04/05** enforce at use, withdrawal and re-entry. Extend [FND-04](FND-04-fault-environment.md#off-system-ledger) with per-cell IDs and [OBS-01](OBS-01-measurements-and-evidence.md#measurement-map) evidence for old sessions, in-flight effects, rollback, reconciliation and clocks. The current lab has one authority. It cannot qualify promotion or partitions. Record redacted outcomes, no tokens, vault contents or signed URLs.

**IAM-04** maps guard, nested lookup, factor, mail and provider failures to `temp_error` without erasing usable caches. Keep true rejections and test both refresh saves. **NET-02** verifies identical origin, web release, signing bytes and compatible secrets including rotation before admission. NET-03 preserves the [NET-01 ingress contract](NET-01-client-proxy-requirements.md#ingress-contract) including requester address, cookie scope, both upgrades, upload limits and no replay. **ISO-01** starts with no eligible server reads. With IAM-06 and CFG-04, obtain an explicit exposure decision for identity, policy, authorization and data age including unseen revocation. Stop if immediate revocation is required. Even approval needs a separate viewer and REL-05.

## Open owner decisions

These are recommendations for the target, not changes to S. Until approved, keep the stricter applicable FND-01 fence and no historical viewing.

1. **Freshness.** Recommend the proposed A1/C3 bound with A3 and original expiry. A shorter C3 window reduces tolerance for missed pulls. Changing A1 to fence on the first miss would stop all public requests and worker effects and close sockets on every affected replica, even before the current verification expires. That alternative needs a separate contract change.
2. **Issuance and auxiliary paths.** Recommend the W fences above for new credentials, signed challenges and external administrative actions even where SQL is read-only. This can interrupt preparation earlier. Exempting stateless preparation could preserve a prompt but requires a separately justified read classification and cannot authorize a new session or download grant. Use X alone for an isolated icon cache. Requiring W there would unnecessarily stop icon fills during blocked SQL commits.
3. **Side effects and atomicity.** Recommend moving invitation cleanup out of reads and assigning incomplete sync, policy lookup and cleanup errors to IAM-04. Extend DB-05 to password, address, stamp, organization recovery and takeover, and DB-06 to coherent bulk units. Separate packages could preserve narrower scope but leave those release risks open until landed. See [DB-01 gaps](DB-01-consistency-boundaries.md#gaps-in-the-plan).
4. **External effects.** Recommend independent rejection and revocation with post-commit notices, including pending invitations in mixed directory imports. Keep RECOVER as the advance-notice exception because it can transfer account control. Requiring all mail could block a rejection while timeout approval proceeds. Relaxing recovery notice would remove a safeguard. JOB-05 should define deduplication and reconciliation for undelivered notices.
5. **Convergence and revocation.** Recommend C11's trigger-specific evidence, retain C4 pending client trials, and close superseded authenticated sockets with IAM-05. Universal convergence needs an additional proven trigger. Leaving sockets open avoids reconnects but needs equivalent recipient checks before each delivery. Resolve N5 actor suppression in BUS-04 while preserving S in BUS-02.
6. **Profile selection.** Recommend starting qualification with the strict C1/C6 copy proposal and no automatic weakening. Asynchronous alternatives expose acknowledged losses. C10 declaration trades a bounded period without cross-site protection for faster restoration, otherwise writes wait for repaired copies. Decide C2/C7 restoration and C5 leases in the fault lab. Faster targets require stronger fencing or more frequent renewal. Decide C8/C9/C12/C13 on measured workload and latency, with writer-near routing until remote execution qualifies. Approving this direction neither approves any C1–C13 number nor releases a profile.
