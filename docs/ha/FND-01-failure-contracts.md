# FND-01 · Deployment and failure contracts

[Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture) · [Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-01-record-deployment-and-failure-contracts) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

Standalone records code paths at [8c567d95](https://github.com/andrewreid/vaultwarden/tree/8c567d959512e6bd6aa7a90a06a1bba93afd5e40) for REL-00 compatibility without new services or required settings. The other rows are PostgreSQL design targets for REL-01 through REL-03. No gate or failure drill is claimed here.

## Failure matrix

**S** supported under the class's ordinary promise, **D** degraded as detailed below, **X** suspended (unavailable or deliberately denied). Read across for **new work** on an already running deployment during the fault. Assume each feature is enabled and unaffected dependencies work. An interrupted request, job or delivery may already have had effects. The operation and job tables define the columns, success boundaries and fences.

| Deployment | Loss | Read | Write | Reserve | Upload | Grant | Bytes | Delete | Config | WS | Push | Purge | Jobs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Standalone | Node | X | X | X | X | X | X | X | X | X | X | X | X |
| Standalone | Writer | X | X | X | X | X | S | X | S | D | X | X | X |
| Standalone | Site | X | X | X | X | X | X | X | X | X | X | X | X |
| Standalone | Bus | S | S | S | S | S | S | S | S | S | S | S | S |
| Standalone | Files | S | S | S | X | D | X | D | S | S | S | D | S |
| One site | Node | S | S | S | S | S | S | S | X | D | D | D | D |
| One site | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| One site | Site | X | X | X | X | X | X | X | X | X | X | X | X |
| One site | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| One site | Files | S | S | X | X | X | X | X | X | S | S | X | S |
| Active-passive | Node at active | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-passive | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-passive | Active site | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-passive | Passive site | S | S | S | S | S | S | S | X | S | S | S | S |
| Active-passive | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| Active-passive | Files | S | S | X | X | X | X | X | X | S | S | X | S |
| Active-active | Node | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-active | Writer | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-active | Site, authority survives | S | S | S | S | S | S | S | X | D | D | D | D |
| Active-active | Site, authority lost | X | X | X | X | X | X | X | X | X | X | X | X |
| Active-active | Bus | S | S | S | S | S | S | S | X | D | S | S | S |
| Active-active | Files | S | S | X | X | X | X | X | X | S | S | X | S |

### Scope and composition

One site balances requests across hosts behind redundant ingress. Active-passive serves from A only. Admit B only after fencing A, verifying the recovery point and promoting if needed. Active-active lets both sites execute edits under one origin against the same writer and coherent file namespace.

- **Node** removes one application host. HA columns describe reachable, admitted survivors with spare capacity. Lost sockets reconnect, origin pushes can be lost, and affected runs await safe takeover. Passive replicas serve only private checks and cannot claim work. Losing one leaves the active service unchanged if durability holds. Standalone loses its only Rocket process and scheduler together (`src/main.rs:73-96`).
- **Writer** means no reachable authoritative SQL service until verified recovery. For standalone this means no usable connection. A reachable read-only database is different. The baseline pool uses the configured URL and checks out connections without a role fence (`src/db/mod.rs:197-269`). Reads may still work, writes can fail partway and scheduled work can still be attempted.
- **Site** means complete site loss. In HA it also covers isolation from authority. A standalone LAN with all local dependencies intact has no remote authority to lose (`src/main.rs:81-96`, `src/db/mod.rs:197-226`). The failed HA side is X throughout, even on a reachable LAN. Active-passive shows the gap before safe activation. Active-active shows the surviving side. A route change alone never elects a writer.
- **Bus** removes only interprocess notifications. Standalone uses local maps (`src/api/notifications.rs:31-42`). Local socket failure can still lose hints. **Files** removes the affected attachment or Send store, with SQL, configuration, keys and scratch space intact. Apply the row separately to each namespace (`src/config.rs:1822-1833`). Independent operations require proven separation in HA.
- **Combine failures by taking the most restrictive result.** In particular the passive-site and surviving-site S entries require the selected durability rule to remain satisfied. If required SQL copies are lost, suspend every SQL mutation, including grants that consume uses, claims and job progress. If required object copies are lost, suspend affected file changes. Keep only independently verified reads while authority holds. If authority is uncertain, use Writer. No automatic relaxation to asynchronous commits.
- **Bytes** covers application-served transfers under an existing grant. Direct presigned reads go to the store in every model (`src/db/models/attachment.rs:57-66`, `src/api/core/sends.rs:509-520`). They may outlive an application, writer or site until expiry or storage enforcement, and fail if the object service is unreachable. No new grant follows from possession of bytes. **Client cache** is independent in every row. Only a previously synced device that can unlock locally can rely on it, without a freshness promise or a new server session.

## Operation classes and acknowledgements

Classify by effects, including nested calls. A hard delete cascading to files takes **Delete** even through an account or organization route. A signed link takes **Grant**, a subsequent transfer **Bytes**. Each row inherits the matrix column and the HA fences below. Standalone success reflects the completed handler steps under the configured backend, with no cross-site guarantee. HA Write success requires the selected SQL durability rule.

| Column and operation | Standalone evidence at baseline | HA success and additional fence |
| --- | --- | --- |
| Read · sync, revision, vault and permission reads | Sync assembles several SQL results including Send and attachment metadata. Revision comes from the guarded user (`src/api/core/ciphers.rs:127-194`, `src/api/core/ciphers.rs:2968-2972`, `src/api/core/accounts.rs:2265-2269`, `src/auth.rs:697-728`). | Current authorized data from the writer. Never return historical data through ordinary `/api/sync`. Metadata does not certify file availability. |
| Write · login, MFA, passkey, API key, SSO and device approval | Token grants use SQL. Device login saves state, even the OIDC callback GET persists flow data, and approval saves before notifying (`src/api/identity.rs:61-130`, `src/api/identity.rs:706-732`, `src/api/identity.rs:1369-1372`, `src/api/identity.rs:1408-1428`, `src/api/core/accounts.rs:2750-2767`). | Issue only after required proof, factors, one-time use and session state succeed. Gate each flow on its providers. Approval status polling is Read (`src/api/core/accounts.rs:2780-2801`). |
| Write · refresh | Device updates and conditional IdP exchange precede success (`src/auth.rs:1556-1598`, `src/api/identity.rs:157-191`). | Revalidate session, device and policy. Persist required changes before returning usable tokens. |
| Write · vault edits, sharing, imports and text Sends | Cipher, attachment metadata, folder and favorite saves are separate steps. Import uses a transaction whose deferred revisions follow commit (`src/api/core/ciphers.rs:708-769`, `src/api/core/ciphers.rs:923-950`, `src/db/mod.rs:363-394`, `src/api/core/sends.rs:235-255`). | Commit coherent related data and revisions together, then notify. Require current access and conflict checks. |
| Write · account key rotation | Re-encrypted data can precede the saved account key. Interruption can leave mismatched keys (`src/api/core/accounts.rs:1799-1902`). | Recheck account version and serialize competing edits. All old or all new after interruption, matching new keys and vault on success. |
| Write · organization, membership, revocation and account administration | Policy and membership changes persist in SQL. Admin deauthorization sends logout before deleting devices (`src/api/core/organizations.rs:2812-2823`, `src/api/core/organizations.rs:3031-3075`, `src/api/admin.rs:504-539`). | Subsequent authorization reflects the committed change, even without a logout hint. No promise to erase offline copies. |
| Write · device trust and push registration | Trust changes save device state. Enabled registration can reach the relay before local save (`src/api/core/accounts.rs:2484-2500`, `src/api/core/accounts.rs:2550-2585`, `src/api/push.rs:87-135`). | Check current device authority. Confirm required registration and SQL changes separately before success. |
| Read / Write · emergency access | Approved view and takeover material are reads. Request, approval, rejection and password takeover persist changes, including factor and membership removal (`src/api/core/emergency_access.rs:455-618`, `src/api/core/emergency_access.rs:662-759`). | Recheck grant, type and status at use. Acknowledge the requested transition only when committed. Attachment access also requires Grant (`src/api/core/emergency_access.rs:625-658`). |
| Write · recipient Send access | Text Send access conditionally increments the counter. File metadata access updates revisions without consuming a use (`src/api/core/sends.rs:418-447`, `src/db/models/send.rs:246-275`). | Enforce validity and limits on one history. Only one concurrent caller may consume the last use. File URL issuance also takes Grant. |
| Reserve / Upload · attachments and file Sends | v2 saves metadata first. Attachment notification can precede bytes. Upload success requires writer close, including legacy attachments (`src/api/core/ciphers.rs:1866-1886`, `src/api/core/ciphers.rs:1981-1993`, `src/api/core/sends.rs:302-324`, `src/api/core/sends.rs:381-415`, `src/util.rs:971-988`). | Reservation promises metadata and upload location only. Completion requires matching durable metadata and bytes readable across admitted replicas. Fence both phases on the intended namespace. |
| Grant / Bytes · attachment and Send downloads | SQL checks precede link creation. File Send counts **before** URL generation, so failure can cost a use. Signing may succeed without readable bytes. Local token GETs need no SQL (`src/api/core/ciphers.rs:1744-1779`, `src/db/models/attachment.rs:57-66`, `src/api/web.rs:228-238`, `src/api/core/sends.rs:449-530`). | Validate access and storage before granting. A URL promises permission within its scope, never completed transfer. Enforce scope and expiry at the serving application or store. |
| Delete · files and cascading removals | Attachment SQL deletion precedes object deletion and can survive an error. File Send ignores recursive delete errors before removing SQL rows. Both can orphan bytes (`src/db/models/attachment.rs:123-152`, `src/db/models/send.rs:293-307`, `src/db/models/cipher.rs:605-619`, `src/db/models/user.rs:509-524`, `src/db/models/organization.rs:775-777`). | Withdraw new access on commit. Require verified removal or detectable pending cleanup. Physical erasure and invalidation of issued URLs need separate evidence. |
| Config · admin save/reset | Admin guard and handlers need no SQL. JSON overrides environment on load. Save changes memory before file write, reset deletes first (`src/api/admin.rs:888-903`, `src/api/admin.rs:922-957`, `src/config.rs:1619-1656`, `src/config.rs:1684-1711`, `src/config.rs:1776-1801`). | Managed policy disables both actions in the application even when healthy. REL-04 separately qualifies conditional publication and activation. |
| WS · authenticated and anonymous hubs | Local subscriptions can connect without SQL, but database-driven updates dry up on writer loss. Queueing can drop stalled subscribers (`src/api/notifications.rs:31-42`, `src/api/notifications.rs:137-195`, `src/api/notifications.rs:342-370`, `src/api/notifications.rs:607-629`). | Best-effort post-commit hints. Keep local delivery on bus loss. Subscribers suppress echoes, respect device exclusions and never republish. Recover gaps by sync and separate approval checks. |
| Push · eligible mobile notifications | Independent enablement, device checks and best-effort relay. Organization cipher pushes are skipped. Logout can already be in flight (`src/api/notifications.rs:488-496`, `src/api/push.rs:164-218`, `src/api/push.rs:276-309`). | Only the committing origin sends push. No subscriber retry or delivery guarantee. Push and WS failure cannot undo an edit. |

## Scheduled work

Standalone starts a process-local scheduler unless `JOB_POLL_INTERVAL_MS=0`. Empty schedules are skipped. A tick spawns tasks without awaiting their completion (`src/main.rs:653-762`). There is no fleet exclusion or durable completion receipt here. **Writer X** means these jobs cannot obtain SQL to do useful work, even though the scheduler still ticks. **Files D** means both purges can run into the partial Delete outcomes above. The HA **Purge** column suspends unsafe scans. **Jobs** covers the remaining enabled runs.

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

Standalone relies on process availability, route guards, pool, model and storage results shown above. It has no HA admission contract. For example, pool acquisition failure can return 503 directly, yet the authenticated request guard maps it to 401 (`src/db/mod.rs:552-563`, `src/auth.rs:705-707`, `src/error.rs:436-446`). Preserve baseline fixtures and review fixes separately.

Each HA operation requires **all** applicable fences. A health check or withdrawn route alone cannot stop existing sessions, jobs or storage requests.

| Owner | Scope and rule |
| --- | --- |
| Ingress and application `AvailabilityPolicy` | Route only to admitted replicas. Check authority, policy freshness, identity and required dependencies per operation and worker. Withdraw isolated service, close stranded sockets and stop writes, administration and shared jobs. Return temporary service errors for outages. Preserve genuine credential rejection. |
| Database controller, role-aware endpoint and SQL transactions | One authoritative history for reads, writes, grants and jobs. Route authoritative reads through the writer too. Fence the old writer including open sessions. Retire stale pools. Infrastructure owns election and promotion. Confirm required history and commit durability before acknowledging changes. A witness cannot supply missing data. |
| File service and application | Reserve, Upload, Grant, Bytes, Delete and Purge require the appropriate namespace and permissions. Fence old credentials and paths, including in-flight writers. Check matching versions separately from SQL. Quarantine suspected orphans before removal. |
| Job store, worker and database | Commit a unique run claim before work. Use database time, expiry and increasing ownership generation. Renew while running. Check owner, generation and expiry in the same transaction as each durable batch, progress change and completion. Completion records committed work, never exactly-once mail. Recheck eligibility before external effects and evaluate timeouts before reminders. |
| Provider selection and worker eligibility | A missing requested distributed store blocks admission. Never fall back to independent local schedulers. Preserve worker opt-out. Before coordination, allow only one legacy scheduler and disable it before claim-based workers start. Passive workers remain ineligible until activation. |
| Origin, subscribers and clients | Fence WS and Push at the origin and local delivery paths as above. Treat a lost response as ambiguous. Neither proxy nor client should replay a mutation blindly. Check authoritative state first, especially for creation, rotation and counted access. |

**Recovery order.** Fence first. Select a joint SQL and file recovery point. The reference goal is to preserve acknowledged vault edits and completed uploads through supported failures. A lagging asynchronous copy requires an explicit loss decision before promotion, including review of lost revocations. Promote once only if needed. Reconnect pools and listeners, verify policy, keys, storage and client operations, then admit traffic and fresh claims gradually. After activation, treat the new serving site as active and apply any remaining faults. Rejoin old sites as followers and fail back deliberately. If both sides wrote, freeze and preserve both histories before repair. Never merge encrypted histories by timestamp.

## Assumptions and open decisions

| Owner | Decision still required |
| --- | --- |
| FND-02, LAB-01/02/06/07 | Set SQL and file recovery points, interruption budgets, job takeover, notification convergence, policy age, load and latency targets. Qualify actual placement, quorum and required copies. REL-03 requires edits executed at both sites. Forwarding alone qualifies only ingress. |
| FND-03, FND-05, CFG-05 | Verify standalone fixtures and define provider defaults, capability checks, bootstrap and version negotiation. HA rows assume immutable managed policy. Repeat topology tests for writable configuration under REL-04. |
| AVL-01/03/04/05, IAM-01/04/06 | Map individual routes, side effects, identity dependencies, error responses, policy expiry and re-entry probes to operating modes. Verify offline client behavior. Historical viewing stays separate and disabled pending ISO and REL-05. |
| DB-01/04/05/06/07 | Specify and test transaction boundaries, concurrency, revision visibility, ambiguous commits and old-session retirement. |
| FIL-01/02/03/04/05, AVL-01 | Conservative HA rows suspend reservations, application transfers without authority and entire unsafe purges. Establish whether finer isolation is safe, how to detect unfinished deletes/uploads and how old signed URLs behave after fencing. |
| BUS-05, JOB-03/04/05/06 | Prove gap recovery, takeover and rejection of stale commits. Define retry, missed-run and external deduplication behavior. Mail or push already submitted can outlive a failure. |

## Acceptance traceability

| FND-01 clause | Evidence |
| --- | --- |
| Standalone, one site, active-passive and active-active during node, writer, site, bus and file loss | [Failure matrix](#failure-matrix) and [composition rules](#scope-and-composition) |
| Supported reads, writes and jobs and what success promises | [Operation classes and acknowledgements](#operation-classes-and-acknowledgements) and [scheduled work](#scheduled-work) |
| Identify which layer fences each operation | [Fences and recovery](#fences-and-recovery) plus the per-operation and job tables |
