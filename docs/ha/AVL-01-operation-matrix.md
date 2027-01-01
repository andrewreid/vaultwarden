# AVL-01 · Operation and capability matrix

[Work package](https://github.com/andrewreid/vaultwarden/wiki/HA-Availability-Policy#avl-01-define-operation-and-capability-matrix) · [Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture#decide-per-operation) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

**Design for review.** Decide per operation on the replica doing the work. A server can safely answer sync yet be unable to refresh the session needed for the next sync. A healthy listener proves neither.

- **Target** throughout, except for explicitly sourced observations. P1–P3 use one PostgreSQL writer, Diesel, OpenDAL, one origin, managed policy and unchanged Bitwarden clients. Distributed configuration and historical viewing have separate gates. No new behavior or qualification is claimed.
- **Evidence** for today's behavior is the [source at 29263f6b](https://github.com/andrewreid/vaultwarden/tree/29263f6bd8ebaf305262c1fb56178519979aa60e) (line numbers below) or the named characterization and its stated limits. Relative to the wiki's `8c567d95`, the changes under `src/` are configuration, tests and the startup guard, including its module declaration. Wiki background at `4dfd97bb` includes the [campaign plan](https://github.com/andrewreid/vaultwarden/wiki/HA-Campaign-Plan) and [isolation proposal](https://github.com/andrewreid/vaultwarden/wiki/HA-Isolated-Site-Viewing).
- [FND-01 failure matrix and composition](FND-01-failure-contracts.md#failure-matrix) set the ceiling. [FND-05](FND-05-provider-rules.md#capabilities-and-combinations) sets provider requirements. **All** [FND-02 objectives, including C1–C13](FND-02-service-objectives.md#contestable-targets), are **proposed**. Use the selected profile and decision parameters in tests. A passing decision test approves no number.

## Modes

These are local serving states. Classify the side reached after routing, including a LAN path. Another surviving site evaluates its own evidence. Apply in this order.

| ID | State | Entry and exit |
| --- | --- | --- |
| O | Offline | Process/site unavailable or no path to it. No server answer on that path. A running process unreachable by one client still evaluates its own authority for other requests and jobs. A stopped process restarts in R. |
| I | Isolated | Reachable side has lost or cannot prove authority, is positively fenced, or cannot bound its authority clock. Withdraw, close both hubs, stop effects even over existing connections. A reachable local database or IdP cannot lift this fence. Restored connectivity leads only to R. |
| R | Recovering | Alive but unadmitted. Includes startup, passive standby, drain, incompatible identity or release, expired policy and re-entry. A standby with no serving grant stays private. Loss of authority during recovery returns an activating side to I. |
| D | Degraded | Already admitted, still authoritative, with at least one impaired capability, including a blocked commit path or a lost peer. Apply the tests below independently. A global fence moves it to I or R. |
| N | Online | Admitted with all selected capabilities verified. Disabled features stay disabled. A secondary failure moves it to D. |

The wiki diagram also uses offline for the user experience after isolation. A reachable fenced side still returns I here. **No historical server data** in any mode (A6). Local unlock of an existing device cache is outside admission, with unknown age and no new trust, refresh, edits for replay or assurance of availability. See [client evidence](#client-evidence).

**Entry barrier.** Follow [FND-05 startup order](FND-05-provider-rules.md#startup-order) and [FND-01 recovery](FND-01-failure-contracts.md#fences-and-recovery). Invalid selection or failed bootstrap can exit before any listener. No fallback provider. For activation fence the previous side and sessions, verify the joint SQL and object point, promote once if necessary, retire pools, reconnect subscriptions, verify current release/revision even after a short gap (A7), keys, namespaces, required copies and representative operations privately. Admit gradually, then permit fresh claims. Do not use D to skip initial checks. A lagging candidate needs a recorded loss decision including revocations. Unknown history stops promotion. Preserve both histories on divergence. C2 governs forced promotion timing, C7 backup rebuild, neither grants authority.

## Evidence supplied to policy

The proposed verified evaluator is synchronous. Observers supply evidence bound to the deployment, site, authority generation, release and observation interval. Treat unknown, expired, contradictory or wrong-scope evidence as failed. An affirmative probe permits an attempt. Actual guard, transaction, storage and provider results can still veto it. Recheck before releasing data, issuing credentials, committing, completing a stream or submitting an external effect. No lock-free snapshot alone can fence in-flight work.

| Key | True only on this evidence | On loss |
| --- | --- | --- |
| A | Infrastructure controller identifies this serving side and current writer history, with old sessions and credentials fenced and a live grant. DB-07 verifies endpoint identity, role and timeline on the pool too. A ping, DNS change or writable session alone is insufficient. | I for lost authority. A verified writer lacking a required synchronous copy instead loses W. |
| T | Controller time correlated with monotonic elapsed time and a measured error bound inside the profile allowance. Check database time for leases and trusted time for JWTs, one-time codes, signed URLs and policy. | I if the grant cannot be bounded. If only a specific proof or deadline is uncertain, fail its key (for example F for a one-time code or AR for an attachment expiry that cannot be verified). |
| K | NET-02 and CFG-05 compare trusted deployment, exact PEM identity, origin including path, web release, secret versions, compatible build and schema. No per-node key creation. | R on mismatch. Never report a local key error as an invalid user token. |
| C | Managed release matched against trusted inputs, including normalized restrictions and schedule. A5 allows only declared compatible overlap. For a future distributed store verify the active revision, original expiry and activation barrier, independently of hints. | R on drift, unknown active restrictions or expiry. See below for bounded verification age. |
| Q | Application connection to the verified writer can obtain a complete authorized result within deadline. Include guard, membership, device, policy, revision and serialization queries. AVL-03 probes a real read and distinguishes a pool failure from leadership loss. | Deny Q and W. One failed query vetoes that response even if the pool probe passed. No standby, empty substitute or partial success. |
| W | Q plus write permission, controller evidence of the profile's required copies and bounded durable commit progress on that history. Confirm at commit. Include blocked synchronous waits even when the writer answers reads. | Fence mutations, new grants, push and workers. Independently verified reads and existing Bytes may continue. Both hubs degrade. |
| AR, SR | For attachments or Sends respectively, FIL-02/04 verify the intended namespace, credentials, client path and exact readable version against trusted completion evidence. An existing grant must independently bind scope, version and expiry. | No affected Grant or application Bytes. No inference from signing success or object existence alone. |
| AW, SW | Per namespace, cross-replica visibility, usable write and cleanup path, recoverable versions, fenced old credentials and profile durability proved by backend status and cross-replica probes. Check scratch separately for uploads. | No affected Reserve, Upload, Delete or Purge. With copy loss alone AR or SR can still pass. Total namespace loss clears both bits for that namespace. |
| U | Writable local multipart scratch with enough capacity and valid limits. Check on allocation and through transfer. | Stop upload. Independent reservation and download need no scratch. |
| B | Dedicated current-writer listener subscribed, publish path healthy and gap checks passing for both hubs. BUS-03/05 observe reconnects, missing probes and incompatible envelopes. | Local delivery only, signal gap, resubscribe, request sync and check approvals separately. |
| H | Local upgrade, channel and recipient checks work for the requested hub. Probe each handshake independently and observe queue eviction. | Reject affected upgrade or close affected connection. No effect on SQL admission. |
| P | Selected identity provider usable for this stage, with correct issuer, discovery, credentials and required exchange or userinfo response. Observe bounded request outcomes. | Only dependent SSO stages fail. An explicit, authoritative refusal differs from a timeout or provider configuration failure. |
| F | Current factor requirements known, required method usable and its state readable and conditionally consumable. Include configured origins, factor secrets, Duo health/exchange, Yubico response or other selected verifier. | Deny that proof. Unknown requirements never mean no MFA. |
| M | Configured mail transport usable, with bounded submission and positive acceptance when required. Probe transport and check actual submission. | Required mail fails the operation. Optional notice may be lost. No promise of inbox delivery. |
| L | Push identity token service and relay usable for the requested action. Check credentials, eligibility and actual relay acknowledgement. | Explicit registration or removal needing the relay fails. Best-effort delivery is lost independently. |
| J | Shared job store on the intended writer accepts conditional run operations. Eligible worker, current schedule, unique UTC occurrence and partition. After claim require matching owner, generation and unexpired lease in each transaction. | Suspend affected work and submissions, including in-flight batches. Resume only on fresh claims. |
| X | Operation-specific auxiliary path verified on use, such as HIBP when configured, the requested web asset or an isolated icon cache/fetch path. | Only that path fails. A verified absence retains its ordinary response. |

**Time and durability inputs.** Use [FND-02 withdrawal and restore](FND-02-service-objectives.md#withdrawal-and-restore-objectives), including the specific fault row. The proposed reference polls authority every 5 s with a 2 s error allowance. Stop at the earliest of controller expiry minus allowance, last successful check plus **C3 lapse**, or positive fencing (FND-02 boundary B, distinct from the bus bit). Promotion waits past expiry plus allowance or positive fencing. From the boundary, zero live responses, commits, upload completions, worker effects or new relay submissions from that side, including work already started. Cancel transfers and close sockets. Earlier relay acceptance can lead to later delivery. **C3 withdrawal** bounds visible withdrawal only. The proposed fast-failure budget is 5 s from refusal or transition to fenced, including at most 2 s acquisition and 2 s more cancellation/commit. A lost or interrupted answer is ambiguous.

Use [profile copy rules](FND-02-service-objectives.md#profiles-and-fixed-assumptions) with C1 for SQL and C6 for files, independently. No automatic downgrade. If C10 permits and an operator records single-site operation, retest against P1 and record the joint point and review deadline. Otherwise keep the affected bits false until copies return. Restore the strict rule when qualified. C8, C9, C12 and C13 affect workload and latency qualification only. Keep imports writer-local under the reference proposal. Forwarding alone leaves REL-03 open.

**Policy age.** Managed policy has no cache-age exception. For REL-04 only, poll at startup, reconnect and A2 (proposed 30 s), prepare or drain before activation (A3), preserve original expiry over restart (A4). Proposed conservative rule for a missed pull while still admitted and guaranteed covered by the activation barrier: until the earlier of original expiry and last verification plus A1 (**C3 policy age**), allow only the rows marked `~` using that last verified policy. Their SQL data and authorization must still be current. At the cutoff or any evidence of supersession fence all public and worker rows. Never start or re-enter on cached verification. This narrower allowance needs owner approval. Default to strict current verification. On failure enter R, except when testing this bounded option in D. See [A1–A7](FND-02-service-objectives.md#policy-and-configuration-age).

## Decision table

The 74 rows give 370 HA cells and 74 standalone controls. Each cell ID is `AVL01.<row>.<column>`, for example `AVL01.LOGIN.D`. S is the standalone control. N, D, I, R and O are the five modes. Append a sorted list of failed keys to identify subcases, for example `AVL01.LOGIN.D.B+P`. Qualify conditional branches by the selected flow, such as `LOGIN.email.issue` or `LOGIN.totp.verify`. Row IDs survive route renames.

1. S returns **=**, unchanged legacy dispatch for every input, even an outage. See [standalone](#standalone-control-and-gaps). **–** means no such standalone operation.
2. For HA take the mode cell. **A** allows the attempt, **T** refuses with the FND-01 temporary service error (proposed HTTP 503, no credential error, no cache), **E** is terminal for this feature/profile, **O** means unreachable. **D** in a cell evaluates the requirements column. **J** allows a due worker step, **F** defers it without effects, **S** skips an optional effect without replay. **H** allows a degraded hub. **V** returns private capability status, including negative readiness. A stopped worker/side does no work. No client mutation is queued.
3. For a **D** cell, require every listed key. W includes Q. A, T (clock), K and C are global except for private probes. `~` marks eligibility for the bounded policy rule above. `0` means no further key. Missing any requirement or required current verification yields **T** for requests, **F** for workers, **S** for optional effects. Otherwise use N. For admitted hubs with Q and H, missing B or W yields **H** instead of A. A failed required check outranks degradation. Any global fence wins. Close an existing socket on T. Private probes and permanent exclusions have literal cells.
4. Select by actual effect before doing it. Combine requirements for nested work and all possible branches until narrowed authoritatively. A failed lookup cannot narrow them. An outage discovered after admission uses the same failed-key result as D. `?` on a key means apply the branch rules below. A dependency absent from the resolved set cannot veto the operation. Evaluate independent optional effects separately after commit. A column turning unsafe mid-request stops further effects. Use T if a response is still possible, otherwise terminate the stream and record ambiguity.
5. These cells assume an enabled route, valid input and an entitled caller. A permits the existing protocol checks, never bypasses them. Only a verified rejection yields the existing terminal credential, permission, conflict or validation response. Missing user input for a working challenge yields the usual challenge, no session. Unavailable evidence needed to decide yields T, including on failure paths. E uses a definitive unsupported/managed response, proposed 400 for an authenticated admin action, no public test routes. Never synthesize an outage as a denial, redirect to login, logout frame or successful empty response.

The last column indexes [client evidence](#client-evidence). The operation description gives the effect that requires each check. The [route index](#route-index) assigns the whole source surface.

### Identity and accounts

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| PRE | Prelogin KDF, known device, registration link check | Q | = | A | D | T | T | O | Login |
| CHAL | Sign passkey login options or SSO prevalidation | W F? P? | = | A | D | T | T | O | Login |
| LOGIN | Password, device creation and session | W F? M? | = | A | D | T | T | O | Login |
| DEVICE | Password grant with approved device request, consume once | W F? M? | = | A | D | T | T | O | Login |
| PASSKEY | WebAuthn grant, consume assertion and update credential | W F M? | = | A | D | T | T | O | Login |
| PERSONAL | Personal API key, issue device access token | W M? | = | A | D | T | T | O | Login |
| ORGKEY | Organization API key, issue organization token | W | = | A | D | T | T | O | Login |
| START | OIDC authorization, record state and set binding | W P | = | A | D | T | T | O | Login |
| CALLBACK | OIDC success or error callback, record result and clear binding | W | = | A | D | T | T | O | Login |
| SSO | Authorization code, verify provider proof, link and redeem | W P F? M? | = | A | D | T | T | O | Login |
| MFA | Challenge preparation, factor verification and recovery during login | W F M? | = | A | D | T | T | O | Login |
| REFRESH | Native session renewal, including SSO authentication only | W | = | A | D | T | T | O | Refresh |
| FEDERATED | Provider-bound refresh or userinfo, persist session | W P | = | A | D | T | T | O | Refresh |
| REQUEST | Create, approve or deny device request | W | = | A | D | T | T | O | Approval |
| POLL | Request status, list or response, verify requester | Q ~ | = | A | D | T | T | O | Approval |
| REGISTER | Registration token, finish, initial password or JIT completion | W F? M? | = | A | D | T | T | O | Login |
| MAIL | Verification, recovery, email change, mailed hint or OTP issue | W M? | = | A | D | T | T | O | Action |
| PROOF | Protected lookup, key retrieval, OTP check, enrollment options | W F? | = | A | D | T | T | O | Action |
| FACTOR | Factor and passkey management including challenge state | W F? M? | = | A | D | T | T | O | Action |
| ACCOUNT | Account, trust, key ID, password, stamp, settings and revocation changes | W M? | = | A | D | T | T | O | Action |
| ROTATE | Rewrap vault and keys, serialize against concurrent edits | W | = | A | D | T | T | O | Action |
| RELAY | Explicit push registration or removal with local state | W L? | = | A | D | T | T | O | Action |

### Data and administration

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| SYNC | Complete vault and revision check | Q ~ | = | A | D | T | T | O | Sync |
| READ | Other authorized metadata, vault, export and policy reads | Q ~ | = | A | D | T | T | O | Action |
| EDIT | Single personal edit, create, folder, archive or soft delete | W | = | A | D | T | T | O | Action |
| COMPOUND | Multiple items or coupled metadata, folder and favorite changes | W | = | A | D | T | T | O | Action |
| SHARED | Shared edit, share or collection assignment, all recipient revisions | W | = | A | D | T | T | O | Action |
| IMPORT | Personal or organization vault import | W | = | A | D | T | T | O | Action |
| ORG | Organization, membership, policy, group, collection, role and key changes | W M? | = | A | D | T | T | O | Action |
| INVITE | Organization invitations or directory import with possible user cleanup | W M? AW? SW? | = | A | D | T | T | O | Action |
| RECOVER | Organization recovery including mandatory notice | W M | = | A | D | T | T | O | Action |
| CONTACT | Emergency trusted list and detail, conditional cleanup | W | = | A | D | T | T | O | Action |
| VIEW | Emergency granted list, policies, approved view or takeover material | Q ~ | = | A | D | T | T | O | Action |
| EMERGENCY | Emergency grant transitions or takeover password change | W M? | = | A | D | T | T | O | Action |
| EVENTS | Collect enabled client events | W | = | A | D | T | T | O | Action |
| ADMINREAD | Admin pages, diagnostics, lists and details | Q | = | A | D | T | T | O | Admin |
| ADMIN | Admin cookie login/logout, SMTP test, user or organization action | W M? | = | A | D | T | T | O | Admin |
| CONFIG | Managed policy save and reset disabled in application | excluded | = | E | E | T | T | O | Admin |
| BACKUP | SQLite admin backup, absent in HA | excluded | = | E | E | T | T | O | Admin |
| TEST | Unsafe test seeder excluded from HA builds | excluded | = | E | E | E | E | O | None |

### Files and Sends

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| SEND | Text creation, owner changes and proven text-only removal | W | = | A | D | T | T | O | Action |
| RECIPIENT | Send token, password or email code issue and consumption | W M? | = | A | D | T | T | O | Send |
| TEXT | Recipient reads text, consume a use | W | = | A | D | T | T | O | Send |
| META | Recipient reads file metadata, advance revision without counting | W | = | A | D | T | T | O | Send |
| ARES | Reserve attachment metadata and quota | W AW | = | A | D | T | T | O | File |
| SRES | Reserve Send metadata and quota | W SW | = | A | D | T | T | O | File |
| AUP | Attachment completion, legacy upload or replacement | W AW AR U | = | A | D | T | T | O | File |
| SUP | Send completion and mismatch cleanup | W SW SR U | = | A | D | T | T | O | File |
| AGRANT | New attachment URL including admin or emergency | W AR | = | A | D | T | T | O | File |
| SGRANT | New file Send URL, consume a use | W SR | = | A | D | T | T | O | Send |
| ABYTES | Existing scoped attachment token at app | AR ~ | = | A | D | T | T | O | File |
| SBYTES | Existing scoped Send token at app | SR ~ | = | A | D | T | T | O | File |
| ADEL | Attachment, hard cipher, vault purge or organization cascade | W AW | = | A | D | T | T | O | Action |
| SDEL | Delete file Send or Send of unresolved type | W SW | = | A | D | T | T | O | Action |
| USERDEL | Delete account including both cascades | W AW SW | = | A | D | T | T | O | Action |

### Delivery, jobs and service endpoints

| Row | Operation and reason | Required in D | S | N | D | I | R | O | Client |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| HUB | Authenticated upgrade, retain socket, check recipient | Q H ~ | = | A | D | T | T | O | Socket |
| ANON | Anonymous approval subscription and addressing | Q H ~ | = | A | D | T | T | O | Approval |
| LOCAL | Deliver eligible local committed hints | W H | = | A | D | S | S | O | Socket |
| BUS | Publish and receive remote hints | W B | – | A | D | S | S | O | Socket |
| PUSH | Eligible origin push or incidental login registration | W L | = | A | D | S | S | O | Socket |
| NOTICE | Optional mail submission | W M | = | A | D | S | S | O | None |
| JP | Send purge | W J SW | = | J | D | F | F | O | Job |
| JT | Trash purge | W J AW | = | J | D | F | F | O | Job |
| JM | Incomplete two-factor warning, then retire record | W J M | = | J | D | F | F | O | Job |
| JA | Due emergency approval, optional notices | W J | = | J | D | F | F | O | Job |
| JR | Eligible emergency reminder after timeouts | W J M? | = | J | D | F | F | O | Job |
| JC | Expired SQL state or event retention | W J | = | J | D | F | F | O | Job |
| ALIVE | Existing public database-backed health routes | Q ~ | = | A | D | T | T | O | Probe |
| LIVE | Private process liveness | 0 | – | A | A | A | A | O | Probe |
| READY | Private readiness by capability | report | – | V | V | V | V | O | Probe |
| INFO | Public metadata, preflight and static protocol answers | 0 ~ | = | A | D | T | T | O | Web |
| WEB | Static web vault, CSS and supporting assets | X ~ | = | A | D | T | T | O | Web |
| ICON | External redirect or internal cached lookup and fill | X W? | = | A | D | T | T | O | Web |
| BREACH | Authorized breach lookup or configured manual response | Q X? | = | A | D | T | T | O | Action |

## Branch rules and acknowledgements

### Login, sessions and effects

- **IdP loss preserves permitted native use.** P applies to SSO prevalidation (proposed early gate), START, SSO and FEDERATED. CALLBACK records an already returned result without another exchange. It grants no session. REFRESH includes `SSO_AUTH_ONLY_NOT_SESSION` where still permitted. FEDERATED covers both provider refresh and the no-refresh-token userinfo path. No substitution across methods or session types. Existing valid access tokens require current local authorization, no live IdP call unless policy requires one. Preserve SSO-only restrictions. The current password and WebAuthn guard is not a blanket API-key prohibition (`src/api/identity.rs:66-115,769-791`, `src/auth.rs:1582-1596`).
- **Missing required MFA blocks that login.** Resolve F for every required proof, including challenge production, state consumption and verification. Password, approval and existing-account SSO compose with MFA when required. A working challenge with no answer yet prompts. A missing verifier, unknown policy, unavailable consumption state or unavailable required mail gives T. A verified wrong answer follows ordinary protocol rejection. No issue on any of those branches. Another explicitly permitted factor can be chosen and checked independently. Never infer that one was satisfied. TOTP needs trusted time and shared replay state, WebAuthn the right origin and challenge, Duo its context and external service, YubiKey its verifier. Remember and recovery require current device or recovery state and their own policy checks. For CHAL require F on passkey options and P on SSO prevalidation. Passkey user verification is F for PASSKEY. For PROOF require F on passkey challenge generation or OTP verification, scoped to that method. Keep the distinct API-key and passkey semantics in [IAM-01](IAM-01-authentication-state.md#who-issues-what). REGISTER needs F for mandatory factor enrollment, including email activation. The current activation error can be ignored (`src/api/core/accounts.rs:682-694`, IAM-04). FACTOR needs F when creating/verifying a factor challenge or validating a provider, not when deleting a factor using independent valid proof.
- M applies when **issuing** email codes or links, mailing hints, testing SMTP, requiring new-device mail or performing organization recovery. It also applies to invitations, registration, SSO address changes, account and emergency transitions on branches requiring successful mail. Proposed precise default for incidental notices: require M when the selected path propagates submission failure, use NOTICE for logged/ignored or spawned delivery. Treat explicit requests to send as required even if currently swallowed. Suppress account-existence differences. No M for checking an already issued code, or an intentionally non-mail path. Never turn a configured mail outage into mail-disabled behavior. For JR require M when mail enabled. JA may commit without it. Any worker notice also requires J. Reconcile ambiguous submissions separately, never promise exactly-once delivery.
- A successful login needs the selected proof, policy, replay checks, session persistence where applicable and current signing identity. No client token before success. W on ORGKEY, CHAL, non-OTP RECIPIENT, admin login and AGRANT is an **issuance fence** even when the handler writes no SQL. W also fences external submissions and operational admin actions. Distinguish a genuine rejection from uncertainty after a provider may have consumed a code or rotated a token.
- **Bus loss permits durable writes.** SQL and the selected file copies decide durability. B only gates BUS. Neither B, H nor L gates an edit or normal session. Send eligible hints after commit, at most one eligible push from the origin, no subscriber push or republish. Suppress echoes and enforce actor exclusions. L applies to RELAY only on branches contacting the relay. Confirm both required effects before reporting registration success. PUSH as an optional login action must not undo authentication. A queue failure, gap or failed relay never rolls back data.

### Database, files and jobs

- Read complete current data. Apply the same tests to the request guard and later queries. Revalidate permissions, security stamp, expected versions and conflict predicates through commit. Commit related data, events required for success and affected revisions together. A shared compound edit must satisfy both classes. Rotation is all old or all new including concurrent edits. Subsequent authorization reflects revocation regardless of hints. No claim of erasing offline copies.
- SQL metadata alone can remain available during file loss. Require proven namespace separation. Otherwise take the union of affected fences. No exemption for a hard cascade based on a preliminary empty list. For INVITE include both AW and SW when cleanup could delete a newly created user on mail failure, unless absence of file references is protected through commit. ADMIN and organization deletions use the cascade rows. Only a transactionally proven text Send can take SEND instead of SDEL. Keep both scheduled purges fenced by their respective namespace even for an apparently empty scan.
- Reserve acknowledges only quota, metadata and a location. For upload, check U (usable scratch, permissions, capacity and request limits), lock the intended version, verify matching readable bytes **after** writing, and acknowledge only with durable copies and committed completion. AR/SR on upload test readability of the namespace before starting and the new version before success. A version need not exist before upload. Include Delete for replacement and mismatch cleanup. Withdraw new access at deletion commit, then remove bytes or record detectable pending cleanup with rollback-safe versions. No success for a partial transfer, silent overwrite or dangling reference.
- Check current access, validity and exact version before a grant. Count text access or a file Send grant conditionally on one history, at most one last use. A granted URL promises scoped permission only. Bytes without Q require independently verifiable version and expiry, otherwise T. **Direct presigned fetches bypass the application** and can outlive all five server states until storage enforcement or expiry. They are outside ABYTES/SBYTES. FIL-05 must measure that exposure separately.
- J at claim means ability to commit a unique claim. Only a committed claim permits work. Use database time for due checks, renewals and generation fences. Stop at the earlier of the authority boundary and last successful renewal plus the C5 stop interval, also immediately on known claim loss. Use [J0–J5](FND-02-service-objectives.md#job-takeover) for C5 renewal, lease and takeover, authority-change invalidation, lag and catch-up. Poll independently of B. No claims with opt-out, empty schedule or inactive feature. After an outage coalesce cleanup, evaluate deadlines before reminders and recheck status at use. F means re-evaluate when eligible, not unconditional replay.
- LIVE reports only a functioning process. READY returns a private capability vector, all public/worker bits false in I/R. Keep ingress away from ineligible operations and recheck at the app even on direct connections. ALIVE stays a database check. Keep public preflights and error rendering behind the fence. X on WEB checks the requested asset or renderer. ICON redirects need valid configured routing, cache hits a valid unexpired entry. Require W for a path that can fetch, fill or remove cache entries, or refuse that path. X on BREACH applies only to configured network lookup. Do not convert a provider outage into a clean result.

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

**S is identity dispatch**, not a simulation of N. With omitted or explicit defaults, do not query new evidence, open another connection, alter guards, add a log line, start extra work or remap responses. Keep disabled routes, limits, cookies, redirects, status/body, ordering and failures. No new selector at REL-00 (`src/provider.rs:21-64`, [FND-05 extraction ownership](FND-05-provider-rules.md#extraction-ownership)). LIVE, READY and BUS do not exist in S. All other rows run their source handlers with legacy configuration and build gates. A dead process serves nothing. Use [FND-03 expectations](FND-03-standalone-baseline.md#what-is-recorded) and [NET-01 ingress contract](NET-01-client-proxy-requirements.md#ingress-contract) as the wire oracle. Below are intentional differences to keep visible until separately fixed.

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

Use one success fixture for each applicable branch of every row, then remove each evidence key independently, repeat with unknown evidence and with the listed combinations. Absence of one optional provider must not change unrelated cells. For each switch, test just before, at and after its cutoff including work already dispatched. Use an active eligible worker with valid ownership for batch cases. Below, keys in the first column are false unless stated. All other applicable evidence passes. D is an already admitted replica. These are expected results, not drill observations.

| Case | Expected cells and reasons |
| --- | --- |
| B | `EDIT.D`, `SHARED.D`, `SYNC.D`, `LOCAL.D`, `PUSH.D`, `POLL.D` A. `BUS.D` S. `HUB.D`, `ANON.D` H. `JC.D` J. |
| P | `LOGIN.D` with permitted password and working required proof, `REFRESH.D`, `SYNC.D`, `CALLBACK.D` A. `START.D`, `SSO.D`, `FEDERATED.D` T. SSO-only still denies prohibited native login. |
| F | `LOGIN.D`, `DEVICE.D` and `SSO.D` needing that factor T. Independent permitted password with no factor requirement A. A verified bad factor with working evidence receives ordinary rejection. |
| M | Required new-device mail, email code issue, `RECOVER.D` T. Existing valid email code check without other mail A. `JM.D` F, `JA.D` J, `NOTICE.D` S. |
| L | Enabled relay operation `RELAY.D` T. `PUSH.D` S. `EDIT.D` and otherwise valid `LOGIN.D` A. |
| W with A and Q true | `SYNC.D`, `POLL.D`, `ABYTES.D`, `SBYTES.D` A. Hubs H. New grants, all session issues, `CONTACT.D`, `PROOF.D`, `META.D` and refresh T. Jobs F. Push S. |
| Q with independent A and AR | Also clear W. `ALIVE.D`, `SYNC.D` and hub upgrade T. `ABYTES.D` A only with independent binding. Loss of A instead forces I even with successful SQL pings. |
| AW alone | `ARES.D`, `AUP.D`, `ADEL.D`, `USERDEL.D` T, `JT.D` F. `AGRANT.D`, `ABYTES.D` A on a verified version. With AR also false both T. Independent `SRES.D` and `SYNC.D` A. Repeat symmetrically for SW/SR and JP. |
| B + SW + SR | `EDIT.D`, `META.D`, `AGRANT.D` A. `SGRANT.D` T before counting. `HUB.D` H. `JP.D` F. |
| J or stale generation | All affected job steps F even if SQL is writable. `EDIT.D` A. Superseded worker cannot resume after store recovery. |
| Missed pull with proposed bounded rule enabled | Before expiry under A3, `SYNC.D` A using last verified policy, `LOGIN.D` T. At expiry `SYNC.R` T, `JP.R` F. Restart and a fresh network path alone leave R unchanged. |
| A or unbounded clock | `SYNC.I`, `ABYTES.I`, `ADMIN.I` T, existing sockets close, `JP.I` F, `NOTICE.I` S. `LIVE.I` A, `READY.I` V with no serving capabilities. A key mismatch with authority intact instead requires R. |

**AVL-02** owns the synchronous test-only policy under [FND-05 parallel work rules](FND-05-provider-rules.md#rel-00-parallel-work-rules). Assert S leaves every legacy decision untouched even with empty evidence, then run the unchanged startup, CFG-01, standalone and provider fixtures. No runtime wiring in that extraction.

**AVL-03** supplies current evidence and separate liveness and readiness. Exercise pingable standby, blocked commit, lost listener, job store, storage, policy and keys. **AVL-04/05** enforce at use, withdrawal and re-entry. Extend [FND-04](FND-04-fault-environment.md#off-system-ledger) with per-cell IDs and [OBS-01](OBS-01-measurements-and-evidence.md#measurement-map) evidence for old sessions, in-flight effects, rollback, reconciliation and clocks. The current lab has one authority. It cannot qualify promotion or partitions. Record redacted outcomes, no tokens, vault contents or signed URLs.

**IAM-04** maps guard, nested lookup, factor, mail and provider failures to T without erasing usable caches. Keep true rejections and test both refresh saves. **NET-02** verifies identical origin, web release, signing bytes and compatible secrets including rotation before admission. NET-03 preserves the [NET-01 ingress contract](NET-01-client-proxy-requirements.md#ingress-contract) including requester address, cookie scope, both upgrades, upload limits and no replay. **ISO-01** starts with no eligible server reads. With IAM-06 and CFG-04, obtain an explicit exposure decision for identity, policy, authorization and data age including unseen revocation. Stop if immediate revocation is required. Even approval needs a separate viewer and REL-05.

## Open owner decisions

These are recommendations for the target, not changes to S. Until approved, keep the stricter applicable FND-01 fence and no historical viewing.

1. **Freshness.** Recommend no cached-policy exception initially. The optional `~` subset would preserve verified reads through a missed pull under A3 but requires proof that disconnected replicas cannot miss an activation. Fencing immediately costs read availability and simplifies that proof. C3 remains open.
2. **Issuance and auxiliary paths.** Recommend the W fences above for new credentials, signed challenges and external administrative actions even where SQL is read-only. This can interrupt preparation earlier. Exempting stateless preparation could preserve a prompt but requires a separately justified read classification and cannot authorize a new session or download grant.
3. **Side effects and atomicity.** Recommend moving invitation cleanup out of reads and assigning incomplete sync, policy lookup and cleanup errors to IAM-04. Extend DB-05 to password, address, stamp, organization recovery and takeover, and DB-06 to coherent bulk units. Separate packages could preserve narrower scope but leave those release risks open until landed. See [DB-01 gaps](DB-01-consistency-boundaries.md#gaps-in-the-plan).
4. **External effects.** Recommend retaining required notice gates and distinguishing committed state from delivery failure, with JOB-05 defining deduplication and reconciliation. Making more notices optional improves availability but can omit user warnings. Requiring all mail blocks unrelated operations and still cannot guarantee delivery.
5. **Convergence and revocation.** Recommend C11's trigger-specific evidence, retain C4 pending client trials, and close superseded authenticated sockets with IAM-05. Universal convergence needs an additional proven trigger. Leaving sockets open avoids reconnects but needs equivalent recipient checks before each delivery. Resolve N5 actor suppression in BUS-04 while preserving S in BUS-02.
6. **Profile selection.** Recommend starting qualification with the strict C1/C6 copy proposal and no automatic weakening. Asynchronous alternatives expose acknowledged losses. C10 declaration trades a bounded period without cross-site protection for faster restoration, otherwise writes wait for repaired copies. Decide C2/C7 restoration and C5 leases in the fault lab. Faster targets require stronger fencing or more frequent renewal. Decide C8/C9/C12/C13 on measured workload and latency, with writer-near routing until remote execution qualifies. No profile is released by this document.
