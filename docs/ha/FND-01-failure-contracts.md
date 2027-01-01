# FND-01 · Deployment and failure contracts

[Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture) · [Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-01-record-deployment-and-failure-contracts) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

Standalone records code paths at [8c567d95](https://github.com/andrewreid/vaultwarden/tree/8c567d959512e6bd6aa7a90a06a1bba93afd5e40) for REL-00 compatibility without new services or required settings. The other rows are PostgreSQL design targets for REL-01 through REL-03. No gate or failure drill is claimed here.

## Failure matrix

**S** supported, **D** degraded, **X** suspended by an active fence, **U** unavailable because a dependency or process is down. Cells describe new work with features enabled. An interrupted operation may already have had effects. Apply the [composition rules](#scope-and-composition) and [column fences](#fences-and-recovery).

| Deployment | Loss | Read | Write | Reserve | Upload | Grant | Bytes | Delete | Config | WS | Push | Purge | Jobs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Standalone | Node | U | U | U | U | U | U | U | U | U | U | U | U |
| Standalone | Writer | U | U | U | U | U | S | U | S | D | U | U | U |
| Standalone | Site | U | U | U | U | U | U | U | U | U | U | U | U |
| Standalone | Bus | S | S | S | S | S | S | S | S | S | S | S | S |
| Standalone | Files | S | S | S | U | D | U | D | S | S | S | D | S |
| One site | Node | S | S | S | S | S | S | S | X | D | D | D | D |
| One site | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| One site | Site | U | U | U | U | U | U | U | U | U | U | U | U |
| One site | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| One site | Files | S | S | X | X | X | X | X | X | S | S | X | S |
| Active-passive | Node at active | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-passive | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-passive | Active site | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-passive | Passive site, required copies remain | S | S | S | S | S | S | S | X | S | S | S | S |
| Active-passive | Passive site, SQL commits blocked | S | X | X | X | X | S | X | X | D | X | X | X |
| Active-passive | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| Active-passive | Files | S | S | X | X | X | X | X | X | S | S | X | S |
| Active-active | Node | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-active | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-active | Site, authority and required copies remain | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-active | Site, authority remains, SQL commits blocked | S | X | X | X | X | S | X | X | D | X | X | X |
| Active-active | Site, authority lost | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-active | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| Active-active | Files | S | S | X | X | X | X | X | X | S | S | X | S |

### Scope and composition

One site balances across hosts. Active-passive serves from A only. Admit B only after fencing A, verifying the recovery point and promoting if needed. Active-active executes edits at both sites against one writer and coherent file namespace behind one origin.

- **Node** removes an application host. HA rows describe admitted survivors. Lost sockets reconnect, origin pushes can be lost and runs await safe takeover. Loss of a passive node leaves active service unchanged if durability holds. Passive replicas have only private checks and no eligible workers. Standalone loses Rocket and its scheduler together (`src/main.rs:73-96`).
- **Site** removes a site. A reachable but isolated HA side must actively fence every column (X), even on its LAN. Active-passive shows the gap before activation. Active-active shows the surviving side. A route change alone never elects a writer.
- **Standalone Writer** means no usable SQL connection. A reachable read-only database has no role fence in the pool (`src/db/mod.rs:197-269`). Reads can work, saves can fail and jobs still attempt work. For example, incomplete-login mail can precede a failed delete (`src/api/core/two_factor/mod.rs:242-269`).
- **HA Writer** means unverified or lost authority, including a reachable standby or read-only endpoint without verified leadership. In the PostgreSQL reference profile this also loses authoritative job claims and notification transport. **Bus** alone removes only the listener or transport. Standalone has only local subscriptions (`src/api/notifications.rs:31-42`).
- **Blocked commits** on a verified writer use the SQL commits blocked rows in every HA topology. This includes loss of a required synchronous copy. Admit only independently verified Read and existing Bytes. WS may stay connected without fresh change hints. Suspend all SQL mutations, job activity, new grants and pushes. Never relax durability automatically. If reads cannot be verified, deny them too.
- **Files** removes the affected attachment or Send namespace, leaving SQL, configuration, keys and scratch intact (`src/config.rs:1822-1833`). Apply separately per namespace. HA may continue independent operations only when separation is proven. If only required object durability is lost, fence Reserve, Upload, Delete and Purge. Allow downloads only from verified versions. Combine faults conservatively. Any denial overrides permission.
- **Bytes** covers application transfers under existing grants. Direct presigned reads go to storage (`src/db/models/attachment.rs:57-66`, `src/api/core/sends.rs:509-520`) and may survive application or authority loss until expiry or storage enforcement. **Client cache** remains independent for previously synced devices that can unlock locally, without a freshness guarantee or new session.

## Operation classes and acknowledgements

Classify by effects. Soft delete is **Write**. Every hard-delete path capable of removing files is **Delete**, including account and organization cascades (`src/api/core/ciphers.rs:2578-2600`, `src/db/models/user.rs:509-524`, `src/db/models/organization.rs:775-777`). Narrower HA admission requires an authoritative check excluding file references through commit. Standalone describes local handler success. HA requires the selected durability rule for each change.

| Column and operation | Standalone evidence at baseline | HA success and additional fence |
| --- | --- | --- |
| Read · sync, revision and permissions | Sync builds a profile and cipher maps. Failed membership or folder assignment queries default to empty, so success can omit organizations or folder IDs (`src/api/core/ciphers.rs:127-194`, `src/api/core/ciphers.rs:2934-2945`, `src/db/models/user.rs:404-441`, `src/db/models/organization.rs:1251-1275`, `src/db/models/folder.rs:219-229`, `src/db/models/cipher.rs:421-426`). Revision uses the guarded user (`src/api/core/accounts.rs:2265-2269`, `src/auth.rs:697-728`). | Read current authorized data from the writer. Fail the whole response with a retryable service error on any failed authoritative query. Never substitute empty data, credential rejection or historical `/api/sync`. |
| Write · login, MFA, passkey, API key, SSO and device approval | Token grants use SQL. Device login saves state, even the OIDC callback GET persists flow data, and approval saves before notifying (`src/api/identity.rs:61-130`, `src/api/identity.rs:706-732`, `src/api/identity.rs:1369-1372`, `src/api/identity.rs:1408-1428`, `src/api/core/accounts.rs:2750-2767`). | Issue only after required proof, factors, one-time use and session state succeed. Gate each flow on its providers. Approval status polling is Read (`src/api/core/accounts.rs:2780-2801`). |
| Write · refresh | A refresh-token lookup error becomes a missing device. The first device save can fail on read-only SQL with default code 400. Both can become `invalid_grant` and log clients out. The later save bypasses that mapping (`src/db/models/device.rs:309-312`, `src/db/models/device.rs:227-256`, `src/error.rs:12-26`, `src/error.rs:83-85`, `src/error.rs:205-214`, `src/auth.rs:1570-1597`, `src/api/identity.rs:157-186`). | Revalidate session, policy and required IdP exchange. Persist device state before issuing tokens. Any authoritative query or save failure fails the whole response with a retryable service error. Reserve credential rejection for verified invalid credentials. |
| Write · vault edits, sharing, imports and text Sends | Cipher, attachment metadata, folder and favorite saves are separate steps. Import uses a transaction whose deferred revisions follow commit (`src/api/core/ciphers.rs:708-769`, `src/api/core/ciphers.rs:923-950`, `src/db/mod.rs:363-394`, `src/api/core/sends.rs:235-255`). | Commit coherent related data and revisions together, then notify. Require current access and conflict checks. |
| Write · account key rotation | Re-encrypted data can precede the saved account key. Interruption can leave mismatched keys (`src/api/core/accounts.rs:1799-1902`). | Recheck account version and serialize competing edits. All old or all new after interruption, matching new keys and vault on success. |
| Write · organization, membership, revocation and account administration | Policy and membership changes persist in SQL. Admin deauthorization sends logout before deleting devices (`src/api/core/organizations.rs:2812-2823`, `src/api/core/organizations.rs:3031-3075`, `src/api/admin.rs:504-539`). | Subsequent authorization reflects the committed change, even without a logout hint. No promise to erase offline copies. |
| Write · device trust and push registration | Trust changes save device state. Enabled registration can reach the relay before local save (`src/api/core/accounts.rs:2484-2500`, `src/api/core/accounts.rs:2550-2585`, `src/api/push.rs:87-135`). | Check current device authority. Confirm required registration and SQL changes separately before success. |
| Read / Write · emergency access | Approved view and takeover material are reads. Request, approval, rejection and password takeover persist changes, including factor and membership removal (`src/api/core/emergency_access.rs:455-618`, `src/api/core/emergency_access.rs:662-759`). | Recheck grant, type and status at use. Acknowledge the requested transition only when committed. Attachment access also requires Grant (`src/api/core/emergency_access.rs:625-658`). |
| Write · recipient Send authentication | For email verification, `send_access` saves an OTP before mailing it, attempts cleanup on mail failure and consumes a valid code by conditional delete before token issuance (`src/api/identity.rs:115-130`, `src/auth/send.rs:118-171`, `src/db/models/send.rs:465-482`). | Issue and consume on one history. At most one consumer per issued OTP. A lost reply leaves consumption ambiguous. Token issuance does not increment the access count. |
| Write · recipient Send access | Text Send access conditionally increments the counter. File metadata access updates revisions without consuming a use (`src/api/core/sends.rs:418-447`, `src/db/models/send.rs:246-275`). | Enforce validity and limits on one history. Only one concurrent caller may consume the last use. File URL issuance also takes Grant. |
| Reserve / Upload · attachments and file Sends | v2 saves metadata first. Attachment notification can precede bytes. Upload success requires writer close, including legacy attachments (`src/api/core/ciphers.rs:1866-1886`, `src/api/core/ciphers.rs:1957-1993`, `src/api/core/sends.rs:302-324`, `src/api/core/sends.rs:381-415`, `src/util.rs:971-988`). | Reservation promises metadata and upload location only. Completion requires matching durable metadata and bytes readable across admitted replicas. Fence both phases on the intended namespace. |
| Grant / Bytes · attachment and Send downloads | SQL checks precede link creation. File Send counts **before** URL generation, so failure can cost a use. Signing may succeed without readable bytes. Local token GETs need no SQL (`src/api/core/ciphers.rs:1744-1779`, `src/db/models/attachment.rs:57-66`, `src/api/web.rs:228-238`, `src/api/core/sends.rs:449-530`). | Validate access and storage before granting. A URL promises permission within its scope, never completed transfer. Enforce scope and expiry at the serving application or store. |
| Delete · files and cascades | Attachment rows go first. File Send attempts object removal before SQL deletion and ignores recursive delete errors. Either can orphan bytes. A later Send SQL failure or organization purge rollback can leave live rows without bytes (`src/db/models/attachment.rs:123-152`, `src/db/models/send.rs:293-307`, `src/db/models/cipher.rs:605-650`, `src/db/mod.rs:373-394`). | Withdraw new access at commit. Remove objects after SQL commit or keep exact versions recoverable on rollback. Require verified removal or detectable pending cleanup. Existing URLs need separate enforcement. |
| Config · admin save/reset | Admin guard and handlers need no SQL. JSON overrides environment on load. Save changes memory before file write, reset deletes first (`src/api/admin.rs:888-903`, `src/api/admin.rs:922-957`, `src/config.rs:1619-1656`, `src/config.rs:1684-1711`, `src/config.rs:1776-1801`). | Managed policy disables both actions in the application even when healthy. REL-04 separately qualifies conditional publication and activation. |
| WS · authenticated and anonymous hubs | The authenticated hub checks the JWT without a device or security-stamp lookup. Both hubs can connect without SQL but lose database-driven updates on writer loss. Stalled subscribers can be dropped (`src/auth.rs:155-157`, `src/api/notifications.rs:31-42`, `src/api/notifications.rs:137-195`, `src/api/notifications.rs:342-370`, `src/api/notifications.rs:607-629`). | Best-effort post-commit hints. Keep local delivery on bus loss. Subscribers suppress echoes, respect device exclusions and never republish. Recover gaps by sync and separate approval checks. |
| Push · eligible mobile notifications | Independent enablement, device checks and best-effort relay. Organization cipher pushes are skipped. Logout can already be in flight (`src/api/notifications.rs:488-496`, `src/api/push.rs:164-218`, `src/api/push.rs:276-309`). | Only the committing origin sends push. No subscriber retry or delivery guarantee. Push and WS failure cannot undo an edit. |

## Scheduled work

Standalone starts a process-local scheduler unless `JOB_POLL_INTERVAL_MS=0`. Empty schedules are skipped. A tick spawns tasks without awaiting their completion (`src/main.rs:653-762`). There is no fleet exclusion or durable completion receipt here. **Writer U** means these jobs cannot obtain SQL to do useful work, even though the scheduler still ticks. **Files D** means both purges can run into the partial Delete outcomes above. The HA **Purge** column suspends unsafe scans. **Jobs** covers the remaining enabled runs.

| Column | Scheduled handler | Work and baseline evidence |
| --- | --- | --- |
| Purge | `purge_sends` | Delete due text and file Sends, log successful deletions (`src/main.rs:669-674`, `src/api/core/sends.rs:62-75`). |
| Purge | `purge_trashed_ciphers` | Hard-delete old trash including attachments, ignoring individual errors (`src/main.rs:676-681`, `src/api/core/ciphers.rs:112-119`, `src/db/models/cipher.rs:660-678`). |
| Jobs | `send_incomplete_2fa_notifications` | Mail before deleting incomplete login records (`src/main.rs:683-689`, `src/api/core/two_factor/mod.rs:220-271`). |
| Jobs | `emergency_request_timeout_job` | Conditionally approve due recoveries before optional mail (`src/main.rs:691-698`, `src/api/core/emergency_access.rs:808-880`). |
| Jobs | `emergency_notification_reminder_job` | Update reminder date before optional mail (`src/main.rs:700-706`, `src/api/core/emergency_access.rs:882-969`). |
| Jobs | `purge_auth_requests` | Expired device approval requests (`src/main.rs:708-712`, `src/api/core/accounts.rs:2825-2832`). |
| Jobs | `purge_duo_contexts` | Expired Duo contexts when enabled (`src/main.rs:714-719`, `src/api/core/two_factor/duo_oidc.rs:341-348`). |
| Jobs | `event_cleanup_job` | Organization event retention when enabled and configured (`src/main.rs:721-729`, `src/api/core/events.rs:437-452`). |
| Jobs | `SsoAuth::delete_expired` | Expired SSO flow state (`src/main.rs:731-736`, `src/db/models/sso_auth.rs:142-155`). |
| Jobs | `SendOTP::delete_expired` | Expired Send codes, independent of file bytes (`src/main.rs:738-743`, `src/db/models/send.rs:509-522`). |

## Fences and recovery

Each column requires both listed HA fences. Ingress routes public requests only to admitted replicas. Application `AvailabilityPolicy` checks authority, policy freshness, identity and required capabilities for every operation and worker. On isolation, withdraw traffic, close stranded sockets and stop writes, administration and shared jobs. Return temporary service errors for outages and preserve genuine credential rejection.

| Column | Primary HA fence | Additional HA enforcement | Standalone equivalent (sources above) |
| --- | --- | --- | --- |
| Read | Application authorization | SQL writer and complete query results | Request guards and pool |
| Write | SQL transaction on current writer | Application proof, access and version checks | Handler and model saves |
| Reserve | SQL metadata commit | Application quota and file namespace checks | Metadata save |
| Upload | File service credentials and namespace | Application verifies bytes and SQL completion on writer | Handler checks and OpenDAL close |
| Grant | Application access and signing checks | Verified file version and SQL writer for access and counters | SQL checks, token or presign |
| Bytes | Application token guard or storage signature | Namespace and expiry, ingress for application GET | Token and local file or direct store |
| Delete | SQL writer and application authorization | Storage credentials and recoverable cleanup | Separate SQL and object deletes |
| Config | Application blocks managed save/reset | Deployment controls immutable policy release | Admin guard, process memory and JSON |
| WS | Application hub admission and recipient checks | Ingress upgrades, local subscriber filtering and client resync | Local hub maps and queues |
| Push | Origin application only | Committed change and eligible recipients, subscribers cannot send | Local relay call |
| Purge | Job lease and generation | SQL writer transaction plus Delete fences | Local scheduler and delete handlers |
| Jobs | Job lease and generation | SQL writer transaction and worker checks before external effects | Local scheduler and handler checks |

Standalone has no HA admission contract. A pool failure can return 503 directly but the authenticated guard maps it to 401 (`src/db/mod.rs:552-563`, `src/auth.rs:705-707`, `src/error.rs:436-446`). Preserve fixtures and review fixes separately.

- **SQL** has one authoritative history for Read, Write, Reserve, Upload completion, Grant, Delete, Purge and Jobs. Infrastructure elects and fences the writer, including existing sessions. Use a role-aware endpoint even for reads. Retire stale pools. Confirm required history and durability before acknowledging changes. A witness cannot supply missing data.
- **Storage** must fence old credentials and paths, including in-flight writers. Verify versions separately from SQL. Quarantine suspected orphans before removal.
- **Workers** commit a unique run claim before work. Renew using database time. Check owner, increasing generation and expiry inside each transaction for durable work, progress and completion. On job store loss, suspend Purge and Jobs, including new claims, durable batches and external submissions. Require fresh claims after recovery. A missing requested store blocks admission. Never start independent schedulers as fallback. Keep worker opt-out and stop the sole legacy runner before coordinated work. Evaluate emergency timeouts before reminders. Completion cannot guarantee exactly-once mail.
- **Clients and proxies** must treat a lost reply as ambiguous. Check authoritative state before retrying creation, rotation, OTP consumption or counted access. Never replay mutations blindly.

**Recovery order.** Fence first. Select a joint SQL and file recovery point preserving acknowledged edits and completed uploads through supported failures. Promotion of a lagging asynchronous copy requires an explicit loss decision, including review of lost revocations. Promote once if needed. Reconnect pools and listeners, verify policy, keys, storage and client operations, then admit traffic and fresh claims gradually. Apply remaining faults to the new active site. Rejoin old sites as followers and fail back deliberately. If both sides wrote, freeze and preserve both histories before repair. Never merge encrypted histories by timestamp.

## Assumptions and open decisions

HA assumes immutable managed policy. Writable configuration requires REL-04 and repeated topology drills. Historical viewing stays disabled pending REL-05. REL-03 requires actual edits at both sites. Forwarding alone qualifies only ingress.

| Accountable package | Decision or evidence still needed |
| --- | --- |
| FND-02 | Set recovery, interruption, convergence, takeover, policy age and workload latency budgets per profile. |
| FND-03 | Verify standalone compatibility fixtures. |
| FND-05 | Define the provider compatibility and bootstrap contract. |
| LAB-02 | Specify placement, quorum and required copies for each multisite profile. |
| AVL-01 | Map operation dependencies to routes and modes, including side effects and any narrower file exemptions. |
| AVL-03 | Distinguish verified reads from commit readiness under blocked writes. |
| AVL-04 | Prove isolation and safe re-entry checks. |
| AVL-05 | Enforce expiry of previously verified policy. |
| IAM-04 | Separate dependency failures from invalid credentials throughout login and refresh. |
| IAM-05 | Define cross-replica revocation behavior, including whether existing sockets must close. |
| IAM-05 | Determine coordination needed for concurrent rotating IdP refreshes. |
| IAM-06 | Verify offline access on supported clients. |
| DB-01 | Identify required authoritative queries and test incomplete sync failures. |
| DB-04 | Prove revision visibility at commit. |
| DB-05 | Prove interrupted rotation leaves matching data and keys. |
| DB-06 | Protect compound mutations including rollback of cascading deletes. |
| DB-07 | Verify old-session retirement and ambiguous commit recovery on promotion. |
| FIL-03 | Detect and recover incomplete uploads and deletes in either ordering. |
| FIL-05 | Qualify old signed URLs after fencing and recovery. |
| BUS-05 | Prove recovery after missed hints. |
| JOB-04 | Prove rejection of stale worker commits. |
| JOB-05 | Define retry and deduplication policy for missed runs and external effects. |
| JOB-06 | Prove takeover after worker or writer loss. |

## Acceptance traceability

| FND-01 clause | Evidence |
| --- | --- |
| Standalone, one site, active-passive and active-active during node, writer, site, bus and file loss | [Failure matrix](#failure-matrix) and [composition rules](#scope-and-composition) |
| Supported reads, writes and jobs and what success promises | [Operation classes and acknowledgements](#operation-classes-and-acknowledgements) and [scheduled work](#scheduled-work) |
| Identify which layer fences each operation | [Fences and recovery](#fences-and-recovery) plus the per-operation and job tables |
