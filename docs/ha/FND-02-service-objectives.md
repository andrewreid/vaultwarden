# FND-02 · Measurable service objectives

[Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture) · [Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-02-set-measurable-service-objectives) · [Failure contracts](FND-01-failure-contracts.md) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

**Status: PROPOSED.** Every number below is a product decision for the repository owner. The **Owner** column reads `Pending` until approved. `Pending · Cn` marks a target listed under [contestable targets](#contestable-targets). Defaults are chosen so DB-07, FIL-05, OBS-01 and the LAB drills can proceed. No latency, recovery or convergence target has been measured and no gate is claimed. SQL round-trip counts are measured by DB-01. Client timings are read from client source by NET-01.

## Revision 1

This revision replaces assumptions with the results of [DB-01](DB-01-consistency-boundaries.md) and [NET-01](NET-01-client-proxy-requirements.md). **No target or budget number changes.** Where a target is not met, the page says so and lists options with one recommendation. The old number stands until the owner decides. New scopes, such as C11 for N3, are proposals and are not applied to the targets here.

| Changed text | Change | Evidence |
| --- | --- | --- |
| Constants: round trips per sync | 21 / 25 / 23 assumed, now 23 / 27 / 25 measured, 26 for an owner in S-large | DB-01, [Results](DB-01-consistency-boundaries.md#results) |
| Constants: client detection and reconnect | Assumptions replaced by source findings. The 30 s is a timeout setting, not a detection bound. There is **one** reconnect attempt, 120 to 300 s after the close. Idle disconnect added. | NET-01, [Client timing evidence](NET-01-client-proxy-requirements.md#client-timing-evidence) |
| Withdrawal and restore | Cold-connection counts added as an input for DB-07. No deadline changes. | DB-01, [Method](DB-01-consistency-boundaries.md#method) |
| N3 | Target unchanged. Source evidence and its gaps described per client class. Server side and client side separated. Options added under C11. | NET-01, [Findings against FND-02](NET-01-client-proxy-requirements.md#findings-against-fnd-02) |
| N3, idle devices | **Proposed scope change under C11:** a device that closed its socket for inactivity would be judged from its next trigger. Not applied. N1 and N2 are not affected. | NET-01, [Client timing evidence](NET-01-client-proxy-requirements.md#client-timing-evidence) |
| N4 | Target unchanged. New handoff: BUS-05, with NET-03 and LAB-01, must show what recovers a pending approval in web, extension and desktop clients. | NET-01, [Client timing evidence](NET-01-client-proxy-requirements.md#client-timing-evidence) |
| Latency budgets | Assumed ceilings replaced by measured counts. Every dependent row is marked met or not met. Options added for rows that are not met. | DB-01, [Results](DB-01-consistency-boundaries.md#results) and [For the owner of FND-02](DB-01-consistency-boundaries.md#for-the-owner-of-fnd-02) |
| Remote import | Floor corrected from 40 s to 200.360 s. Batching is no longer named as enough for the remote column, as the fixed exchanges alone exceed it. | DB-01, [Results](DB-01-consistency-boundaries.md#results) and [For the owner of FND-02](DB-01-consistency-boundaries.md#for-the-owner-of-fnd-02), item 5 |
| Consistency checks | Strict-rule and remote-column rows now list where they fail. WS restore against the reconnect attempt added. Node restore against client detection removed. | Both, as above |
| C1, asynchronous SQL | The gain is stated per commit that waits, not per write | DB-01, [Results](DB-01-consistency-boundaries.md#results) |
| C4 | The 120 s alternative is marked as not achievable with stock web, extension and desktop clients. Default unchanged. | NET-01, [Findings against FND-02](NET-01-client-proxy-requirements.md#findings-against-fnd-02) |
| C9 | Measured overruns, compound edits and the recommendation added, with writer-near forwarding as the initial deployment for remote writes | DB-01, [For the owner of FND-02](DB-01-consistency-boundaries.md#for-the-owner-of-fnd-02) |
| C11, C12, C13 | New decisions: scope of N3, edits of shared items, budgets that are not met outside the remote column | NET-01 and DB-01, as above |
| Decisions for other packages | DB-01 and NET-01 rows record their results. DB-04 and DB-06 get **proposed** acceptance additions. DB-07 and NET-05 updated. NET-03 and LAB-01 get the tests with running clients, which is a new role for LAB-01 here. BUS-05 gets the N4 handoff. | Both, as above |
| Work without a package | Three handoffs without an owner: a write-path reduction, a sync reduction and import batching | DB-01, as above |

**Release rule.** A profile is released only when every target that [applies](#applicability) to it is present, owner-approved and measured as passing. A missing applicable target blocks release whatever its owner status.

Terms, loss rows, columns (Read … Jobs) and cell values (S, D, X, U) are those of [FND-01](FND-01-failure-contracts.md#failure-matrix). This page adds numbers to those cells and never widens one.

## Profiles and fixed assumptions

| ID | Profile (FND-01 row) | Gate | Reference acknowledgement rule for SQL commits | Required copies of each acknowledged object | Assumed layout (LAB-02 owns the final placement) |
| --- | --- | --- | --- | --- | --- |
| P0 | Standalone | REL-00 | Local handler success, unchanged | Unchanged | One process, any supported backend. Compatibility only. |
| P1 | One site | REL-01 | Durable on the writer and one in-site synchronous standby | 2 independent failure domains in the site | 3 application replicas on distinct hosts, 3 database members |
| P2 | Active-passive | REL-02 | **Strict:** durable at A and at one member in B | 1 durable copy at A and 1 at B | Two sites, each with 2 application replicas and 2 database members |
| P3 | Active-active | REL-03 | **Strict:** durable at the writer site and at least one other data-bearing site | Durable at 2 of the 3 data-bearing sites | 2 serving sites with 2 replicas each, 3 data-bearing sites, one writer |

**Declared single-site durability.** When only one data-bearing site remains, the strict rule cannot be met. Mutations stay X until an operator records the decision to run that site under the P1 rule (in-site synchronous standby and two in-site object copies). While declared, the deployment makes no cross-site RPO claim, and the strict rule returns once a qualifying remote copy exists. This is never automatic (C10). The record holds the verified joint SQL and file recovery point, the start time, the accepted duration or review deadline (default: review within 24 h), the backup bounds that apply meanwhile and, later, the confirmation that strict durability resumed. No mutation is acknowledged before the record exists.

| Constant | Value | Source |
| --- | --- | --- |
| Server WebSocket ping | 15 s | `WS_PING_INTERVAL` (`src/api/notifications.rs:49`) |
| Server closes a silent socket | 30 to 45 s after the last inbound frame | `WS_CLIENT_TIMEOUT`, checked on each 15 s tick (`src/api/notifications.rs:54`, `:241-243`) |
| Scheduler poll | 30 s | `JOB_POLL_INTERVAL_MS` default (`src/config.rs:596`) |
| Pool acquisition wait, baseline default | 30 s, acquisition only | `DATABASE_TIMEOUT` (`src/config.rs:829`, `src/db/mod.rs:231`) |
| Inter-site round trip used for budgets | 40 ms, in-site ≤ 1 ms | Architecture example |
| Sequential SQL round trips per sync | With groups enabled: 23 for S-personal, 27 for S-org, 25 for a member in S-large and 26 for an owner. Two of each are pool checks of a connection. | **Measured, DB-01** ([scope](#latency-budgets)) |
| SignalR server timeout setting for web, extension and desktop | 30 s | Source default. Measure detection in the pinned running clients. |
| Web, extension and desktop client reconnect | One attempt, 120 to 300 s after the close. If it fails, nothing further is scheduled on that path. | NET-01, from client source. Running clients are unverified (NET-03, LAB-01). |
| Web and desktop idle disconnect | After 10 min without activity. Activity starts a new connection. | NET-01, from client source |

## Applicability

| Targets | P0 | P1 | P2 | P3 |
| --- | --- | --- | --- | --- |
| RPO, withdrawal and restore | Compatibility comparison only | Yes | Yes | Yes |
| Latency | Ratio to baseline only | Yes | Yes | Yes, both columns |
| N1, N5 | Local delivery, ratio to baseline | Yes | Yes | Yes |
| N2 to N4 | No | Yes | Yes | Yes |
| J0 to J5 | No. Local scheduler unchanged, one runner. | Yes | Yes | Yes |
| A1 to A4 | No | Distributed mode only (REL-04) | Distributed mode only | Distributed mode only |
| A7 | No | Both modes | Both modes | Both modes |
| A5 | No | Managed mode | Managed mode | Managed mode |
| A6 | Yes | Yes | Yes | Yes |
| Backup rebuild | No claim | Yes | Yes | Yes |

## Recovery point objectives

The reference goal is **zero loss of acknowledged vault writes and completed uploads through supported failures** (FND-01 cells S, D or X). SQL and file loss are counted separately, as a number of lost acknowledged operations.

| Profile | Loss (FND-01 row) | SQL RPO | File RPO | Owner | Rationale |
| --- | --- | --- | --- | --- | --- |
| P0 | Any | No HA claim. Same durability as baseline. | Same as baseline | Pending | Compatibility only. |
| P1 | Node, Bus | 0 | 0 | Pending | No data-bearing member is lost. |
| P1 | Writer | 0 | 0 | Pending | The synchronous standby holds every acknowledged commit. |
| P1 | Files | 0 | 0 | Pending | Upload and Delete are X, so nothing completes without durable bytes. |
| P1 | Site | ≤ 5 min | ≤ 1 h | Pending · C7 | Cell is U. Only the backup rebuild applies. |
| P2 | Node at active, Writer, Bus, Files | 0 | 0 | Pending | As P1. |
| P2 | Active site | 0 | 0 | Pending · C1, C6 | B already holds the acknowledged history and one copy of each object. |
| P2 | Passive site, SQL commits blocked | 0 | 0 | Pending · C1 | Mutations pause rather than acknowledge without the required copy. |
| P2 | Passive site, required copies remain | Not applicable to the two-site layout | Not applicable | Pending | Losing B removes a required copy. A layout with a third data-bearing member must be qualified separately before this row is claimed. |
| P3 | Node, Writer, Bus, Files | 0 | 0 | Pending | As P1. |
| P3 | Site (all three rows) | 0 | 0 | Pending · C1, C6 | A verified surviving site holds the history and objects. Zero is claimed only for a verified recovery point. |
| P1 to P3 | Backup rebuild | ≤ 5 min before the cutoff | ≤ 1 h before the cutoff | Pending · C7 | Continuous log archive. Object backup runs at a longer interval. |
| P2, P3 | Second site loss under declared single-site durability | Backup rebuild values | Backup rebuild values | Pending · C10 | No cross-site claim exists in that state. |

Rules that make these testable:

- **Completed upload** means the upload request was acknowledged. Acknowledge only after the bytes are durable in every required copy and the SQL completion is committed. A reservation is not a completed upload.
- **File-only durability loss** (a required object copy is unreachable while SQL is healthy) fences Reserve, Upload, Delete and Purge only. **SQL copy loss** uses the "SQL commits blocked" row. Neither relaxes the other automatically.
- **Ambiguous operations** (reply lost) are excluded from the loss count, listed, and must be wholly present or wholly absent after recovery.
- **Expected state at the verified recovery point.** For each ledger object: an acknowledged upload with no later acknowledged delete has its exact version readable with a matching checksum. An acknowledged delete yields no Grant, and its bytes are removed or detectably pending cleanup. Rows without bytes are flagged and never served. Bytes without rows are quarantined.
- **Time windows** are measured against a named cutoff T0, the fault instant on the drill clock. Everything acknowledged before T0 minus the window must be present. Later losses are listed.
- **Unverified recovery point.** Only comparison with the ledger passes an RPO. Fencing keeps the service safe but proves nothing about loss. A recovery point that cannot be verified is recorded as unverified and fails.

### Asynchronous alternatives

Not the reference. A deployment using either is labelled asynchronous in its support claim.

| Alternative | Declared loss window | What can be lost | Cost avoided | Owner |
| --- | --- | --- | --- | --- |
| SQL: in-site synchronous, remote asynchronous | ≤ 30 s before T0. Steady lag target p99 ≤ 5 s. | Any acknowledged Write in the window, **including revocations, rotations and Send access counts** | One inter-site round trip per commit that waits. Single-site loss no longer blocks writes. | Pending · C1 |
| Files: asynchronous cross-site copy | ≤ 15 min before T0 | Bytes of acknowledged uploads. Their rows survive and are flagged. | Upload acknowledgement no longer waits for the remote copy. | Pending · C6 |

Every promotion of a candidate that is behind the last acknowledged commit or object needs the recorded loss decision required by FND-01, listing known and possible losses, even inside the window. Promotion stops while lag is unverified. A recovery point that is unverified or outside the window is a failed drill, even if an operator proceeds.

## Withdrawal and restore objectives

**Withdraw** is the deadline for the affected side to reach its FND-01 cell and visibly stop: routes withdrawn, sockets closed, new requests refused. **API** means Read, Write, Reserve, Upload, Grant, Bytes and Delete are S again at the public origin. Config stays X in managed mode in every row and is probed as refused. Old signed URLs are exercised separately by FIL-05.

| Profile | Loss (FND-01 row) | Clock starts | Withdraw ≤ | API ≤ | WS upgrades ≤ | Push ≤ | Jobs and Purge ≤ | Mode | Owner |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| P0 | Any | Process start | n/a | Start-to-ready ≤ 1.10 × baseline | Same | Same | Same | Manual | Pending |
| P1 | Node | Fault | n/a | 10 s | 10 s | 10 s | J1: 120 s | Automatic | Pending |
| P1 | Writer | Fault | 10 s | 60 s | 60 s | 60 s | J2: 120 s | Automatic | Pending |
| P1 | Site | Rebuild declared | n/a | 4 h by backup rebuild | 4 h | 4 h | 4 h | Operator | Pending · C7 |
| P1 | Bus | Fault. Transport return for the WS column. | 10 s to show WS as D | 0 s, no interruption | Listeners resubscribed 30 s | 0 s | 0 s | Automatic | Pending |
| P1 | Files | Fault. Verified storage return for restore. | 30 s for Reserve, Upload, Grant, Bytes, Delete, Purge | Read and Write 0 s. File columns 5 min. | 0 s | 0 s | Jobs 0 s. Purge 5 min. | Automatic after verification | Pending |
| P2 | Node at active, Bus, Files | as P1 | as P1 | as P1 | as P1 | as P1 | as P1 | as P1 | Pending |
| P2 | Writer, in-site candidate | Fault | 10 s | 60 s | 60 s | 60 s | J2: 120 s | Automatic | Pending |
| P2 | Active site, forced | Fault | 30 s at A | 15 min at B under declared single-site durability | 15 min | 15 min | Eligible 15 min. First claim 16 min. | Operator | Pending · C2, C10 |
| P2 | Active site, planned | Operator start | n/a | Mutations 60 s. Read 60 s. | 60 s. Devices per N3. | 60 s | 120 s | Operator | Pending |
| P2 | Passive site, SQL commits blocked | Fault | 10 s for mutations | Read and existing Bytes 0 s. Mutations 15 min by operator declaration. | 0 s, stays D | With mutations | Eligible with mutations. First claim 60 s later. | Operator | Pending · C10 |
| P3 | Node, Bus, Files | as P1 | as P1 | as P1 | as P1 | as P1 | as P1 | as P1 | Pending |
| P3 | Writer | Fault | 10 s | 120 s | 120 s | 120 s | J2: 180 s | Automatic | Pending |
| P3 | Site, authority and required copies remain | Fault | 30 s at the lost side | 60 s. 120 s if the lost site held the writer. | Same as API | Same as API | J1: 120 s. J2: 180 s if the writer moved. | Automatic | Pending |
| P3 | Site, authority remains, SQL commits blocked | Fault | 10 s for mutations | As the P2 blocked row | 0 s, stays D | With mutations | Eligible with mutations. First claim 60 s later. | Operator | Pending · C10 |
| P3 | Site, authority lost | Fault | 30 s | 30 min | 30 min | 30 min | Eligible 30 min. First claim 31 min. | Operator | Pending · C2 |
| P2, P3 | Strict rule restored | Qualifying remote copy at zero lag | n/a | Strict acknowledgement within 60 s, no interruption | n/a | n/a | n/a | Operator confirms | Pending |
| P2, P3 | Re-entry of a returned site | Link and dependencies back | n/a | Member caught up and replicas admitted: 30 min on an unchanged timeline, 4 h by reseed | After admission | After admission | Eligible only after admission. Fresh claims 60 s later. | Operator | Pending |
| P2, P3 | Any isolated side | Isolation | 30 s | None until re-entry | None | None | None | Automatic fence | Pending · C3 |

Rationale by mechanism: node rows are an ingress check every 2 s with 3 failures. Writer rows are one controller lease expiry, one promotion and pool retirement, doubled where the election may cross sites. Operator rows cover fencing, the recovery-point check, one promotion and 5 min of admission checks. Isolation is three missed 5 s authority checks (15 s) plus socket closure and route withdrawal.

**Authority deadline (all HA profiles).** Each grant of authority carries an expiry D on the authoritative clock of the database controller. Request admission, worker claims and file-service credentials at a side all expire at or before D minus a recorded clock-error allowance (default 2 s). A local check never extends D. A new writer is promoted only after D plus the allowance, or after positive fencing of the old side is confirmed. Replicas recheck every 5 s and treat 15 s without a successful check as loss even if D is later.

**Zero-escape rule.** Authority is lost at boundary B: the earliest of D minus the allowance, the 15 s lapse, or confirmed positive fencing. From B the side must produce 0 live responses built from its data, 0 acknowledged commits, 0 upload completions, 0 job effects and 0 new mail or push submissions. This covers requests, SQL sessions, uploads and workers already in flight. Mail or push accepted by a relay before B and delivered later is counted separately and is not a failure. The 30 s deadline covers only observable withdrawal. It is not a stale-read allowance.

**Fast failure.** While a column is X a new request gets a retryable service error within 5 s: at most 2 s pool acquisition, at most 2 s more to cancel a statement or commit, then the reply. A request in flight when the column turns X fails the same way within 5 s, so within 15 s of a writer fault. Its outcome is ambiguous and is never replayed automatically. P0 keeps the 30 s default.

**Cold connections (input for DB-07, not a target).** A new database connection prepares each distinct statement once, which adds round trips. Measured, DB-01, for the sync of an empty personal vault after a server restart:

| Connection state | Round trips | At 40 ms |
| --- | --- | --- |
| Has run the sync before | 23 | 920 ms |
| First use after the restart, access token from before | 43 | 1 720 ms |
| After the restart and then a login | 40 | 1 600 ms |

The counts exclude connecting and logging in to PostgreSQL. They hold for this request on this path only. No failover was measured. DB-07 owns which connections exist after a failover and which requests come first. It must include this cost when it shows that the API deadlines above hold, and that [latency budgets](#latency-budgets) hold again within 5 min.

## Notification convergence

Delivery is counted at the intended client, against a fixed committed revision R or approval state.

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| N1 | Live hint to a device on another replica or site | Frame received p95 ≤ 1 s, p99 ≤ 3 s after the editor's acknowledgement. A frame received before that acknowledgement counts as delivered at 0 s. ≥ 99.9 % received in a fault-free window. | Pending | One `NOTIFY` hop and a local socket write. Best effort, so a ratio is stated. |
| N2 | Gap recovery, socket stayed connected | Every replica resubscribed ≤ 30 s and every connected device holds R ≤ 60 s after the transport is usable again | Pending | Detect gap, resubscribe, send a refresh hint. No replay assumed. |
| N3 | Device whose socket dropped | Device holds R ≤ 420 s after the later of its socket loss and the row's WS restore | Pending · C4, C11 | 30 s detection + 300 s client delay + 60 s sync + 30 s margin. Assumes that the client's one scheduled attempt and the sync after it both succeed. See [N3 by client class](#n3-by-client-class). |
| N4 | Pending device approval | First status poll after the approver's acknowledgement returns approved on any admitted replica. Socket delivery per N1. After a gap the requester obtains it ≤ 60 s. | Pending | Status polling is an authoritative Read, independent of the bus. |
| N5 | Duplicate and stray effects | Per committed eligible change: at most 1 push submission, sent by the origin. 0 frames to the acting device. 0 frames or pushes for a rolled-back change. | Pending | FND-01 Push and WS contracts. |

### N3 by client class

**The N3 rule above, its [measurement definition](#measurement-definitions) and the N3 row of OBS-01 remain in force, pending, until the owner decides C11.** This section describes the evidence and the proposal. It does not change the rule.

Two different things converge after a socket drop:

- **Server-side convergence** is what the system controls: the hubs accept upgrades, and an admitted replica returns R to a client that connects or syncs.
- **Client-observed convergence** is when the device holds R. It also needs the client to reconnect or sync, and that sync to succeed.

**Evidence.** Source shows one scheduled attempt 120 to 300 s after close. A successful start requests a catch-up sync. A successful upgrade does not prove that the device holds R, as the sync after it can fail. Verify both the upgrade and the client holding R in the pinned running builds. Not verified yet: detection under a blackhole, timers in running clients, and the time from restore to R. NET-03 and LAB-01 own these tests. LAB-01 and the release gates own mobile push.

| Client (build pinned by NET-01) | Trigger after a loss, from source | What must still be verified | Case without a time bound |
| --- | --- | --- | --- |
| Web vault 2026.11.5 | One attempt 120 to 300 s after close. A successful start requests a sync of the active account. | Detection, the attempt, the upgrade and the device holding R | A failed attempt or a failed sync. NET-01 names activity after an idle period and a reload as later triggers. |
| Browser extension 2026.11.0 | As web. New subscription when activity resumes after idle. | As web, and worker restart | As web. The 5 min background task is gated by a 6 h sync age, so it gives no short bound. |
| Desktop 2026.11.0 | As web | As web | As web |
| CLI 2026.11.0 | None, it has no socket. The user or a script runs a sync. | The command returns R | Until the next command |
| Android 2026.11.1 | Push, or vault entry when the last sync is older than 30 min. It has no socket. | Push delivery, the check on entry and the device holding R | Until push arrives or the vault is entered with a sync older than 30 min |
| iOS 2026.11.0 | Push, or the vault list appearing, with a minimum age of 30 min. It has no socket. | As Android | As Android |

FND-01 promises no push delivery, and pushes for organization ciphers are skipped. For those items, mobile devices depend on the 30 min check.

**Idle devices.** Web and desktop clients close their socket on purpose after 10 min without activity. Activity starts a new connection, which requests a sync. If that start fails, the client schedules the same single attempt. C11 proposes to judge such a device from its next trigger and not as a socket drop. This page proposes no change to N1 or N2. N2 already covers only sockets that stayed connected.

**Restore deadlines against the single attempt.** The attempt is timed from the client's close. The rows start at a fault, at an operator action or at a declared rebuild. The comparison is illustrative and assumes that the row's clock and the socket loss coincide. If detection occurs within 30 s and the scheduled timer fires within its source delay, the illustrative attempt window is 120 to 330 s after the loss.

| Rows | Clock starts | WS restore ≤ | Deadline against the illustrative window |
| --- | --- | --- | --- |
| P1, P2 and P3 Node | Fault | 10 s | Before the window |
| P1 Writer, P2 Writer | Fault | 60 s | Before the window |
| P2 Active site, planned | Operator start | 60 s | Before the window |
| P3 Site, authority and required copies remain | Fault | 60 s, or 120 s if the lost site held the writer | Before the window at 60 s. At 120 s there is no scheduling margin. |
| P3 Writer | Fault | 120 s | No scheduling margin |
| P2 Active site, forced | Fault | 15 min | After the window. The attempt can be used up if the ingress recovers late. |
| P3 Site, authority lost | Fault | 30 min | As above |
| P1 Site | Rebuild declared, later than the loss | 4 h | As above |

The deadlines do not decide the outcome, as an ingress can recover before its deadline. The ingress must actually admit the client when it attempts to connect. Measure the upgrade and subsequent sync separately.

Options for N3 (C11):

| Option | Consequence |
| --- | --- |
| **A. Scope the bound by trigger (recommended)** | Uses only triggers that exist in the pinned clients. Retains C2's 15 min and 30 min forced-failover objectives. Clients whose attempt is exhausted during recovery need a later trigger. The support claim must say that they can stay stale without a time limit until then. |
| B. Keep 420 s for every client, with today's clients | Requires a demonstrated recovery mechanism for every supported cohort and fault, including P1 rebuild. None is known. The authenticated hub's timer cannot recover CLI, Android or iOS, which have none. NET-02 must show that every admitted replica accepts the same token at the same `DOMAIN`. For socket clients, NET-03 and NET-04 must show that an admitted surviving ingress is ready when the earliest scheduled attempt starts, that the attempt upgrades successfully, and that the subsequent sync reaches R within the current 420 s N3 window. Earlier promotion (C2 alternative) is one dependency where applicable. It does not establish the rest, and it does not help a P1 rebuild. |
| C. Keep 420 s for every client, with changed clients | Needs a retry or a periodic sync in each cohort. Client changes are out of scope. |

Option A would replace N3 with these parts:

| Part | Proposed target |
| --- | --- |
| Server side, only in rows that admit clients and define a WS restore deadline after an interruption (the rows of the table above) | Both hubs accept upgrades by the row's WS deadline. A test client that connects or syncs from then on holds R ≤ 60 s after it starts. |
| Web, extension and desktop, when the scheduled attempt and its sync succeed | Device holds R ≤ 420 s after the later of its socket loss and the row's WS restore |
| Web, extension and desktop, after a failed attempt, a failed sync or an idle disconnect | Device holds R ≤ 60 s after its next trigger reaches an admitted replica. No bound on when that trigger comes. |
| CLI, Android and iOS | Device holds R ≤ 60 s after its own trigger reaches an admitted replica. No bound on when that trigger comes. |

Reason for A: no proxy or server behaviour that restarts an exhausted client is known. The 60 s is the sync share already in N3. It is a target to test, not a result.

Options for the 120 s alternative in C4:

| Option | Clock starts | Stops | Consequence |
| --- | --- | --- | --- |
| **A. Withdraw it for stock web, extension and desktop clients (recommended)** | No 120 s metric for them | n/a | The alternative allows 30 s for the reconnect. Source shows a wait of at least 120 s. |
| B. Restate it as server-side only | WS readiness: both hubs accept upgrades | A test client that connects at that moment holds R | Excludes the restore time and the client's delay, so it says nothing about real devices. With the same clock, the 60 s in C11 is stricter. |

**N4 remains a separate 60 s acceptance test and is unchanged.** Android and iOS poll for an approval every 4 s. NET-01 records no reconnect timer for the anonymous hub in the web, extension and desktop clients. BUS-05 stays accountable for the recovery of a pending approval. NET-03 and LAB-01 supply the evidence with running clients.

## Job takeover

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| J0 | Lease parameters | Lease 60 s from the last successful renewal. Renewal attempts 20 s and 40 s after it. The worker stops durable work and new external submissions at min(B, last successful renewal + 50 s), so the 50 s stop applies even while authority stays healthy. | Pending · C5 | Two attempts precede the stop. 10 s separates the stop from the earliest takeover. |
| J1 | Takeover after worker or node loss | Another worker commits a claim with a higher generation ≤ 120 s after the fault | Pending · C5 | Up to 60 s of lease + 30 s poll + 30 s margin. |
| J2 | Takeover after an authority change | Claims made before the change grant nothing after it. The first claim carries a higher generation whatever lease time is left, ≤ 60 s after workers become eligible. Workers become eligible with the row's API restore, never before. From the fault: 120 s for an in-site writer change, 180 s for a P3 writer loss or a P3 writer-site loss where authority and required copies remain, 16 min for a P2 forced failover, 31 min for P3 authority lost. | Pending | Poll 30 s + 30 s margin. Does not depend on lease expiry. |
| J3 | Stale worker | 0 accepted progress, completion or handler writes from a superseded generation. 0 external submissions after its stop deadline. | Pending | FND-01 lease and generation fence. |
| J4 | Start lag without faults | Due run claimed ≤ 60 s after its scheduled instant. Exactly one run per job, instant and partition. | Pending | Two poll intervals. |
| J5 | Missed runs after an outage | At most one catch-up run per cleanup job. Emergency timeouts evaluated before reminders. | Pending | Coalescing rule from the architecture. |

Claims are polled, so J1 and J2 hold with the bus down.

## Policy and configuration age

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| A1 | Maximum policy age | 120 s since the last successful verification of the active revision. Past it the replica fences every column. | Pending · C3 | Two missed pulls plus margin. No stale-tolerant class exists until AVL-01 proposes one. |
| A2 | Periodic pull | Every 30 s, also on startup and reconnect | Pending | Convergence must not depend on hints. |
| A3 | Activation | Activation commits only after every admitted replica and worker is prepared or drained, ≤ 120 s after publication. From the activation commit, 0 operations are admitted under superseded restrictions. All admitted replicas report the revision active ≤ 60 s later, hint or no hint. | Pending | Draining precedes activation, as the architecture requires. The 60 s bounds reporting only. |
| A4 | Restart | Age and original expiry survive restart. 0 operations admitted on expired policy. | Pending | AVL-05. |
| A5 | Managed release mismatch | Releases with identical restriction-affecting fields (authentication, signup, isolation limits, schedules, feature flags) may overlap ≤ 10 min. Any other release pair has 0 overlap: old replicas and workers drain before new ones are admitted, with a planned API interruption ≤ 60 s. 0 mismatched admitted replicas outside a declared rollout. | Pending | Immutable policy cannot go stale, so mismatch is bounded instead of age. |
| A6 | Historical viewing age | 0 (disabled) | Pending | REL-05 and ISO-01 own any other value. |
| A7 | Re-entry | A returning replica or site verifies the current revision or release before admission, whatever its policy age. 0 admissions before that. | Pending | An outage shorter than A1 must not skip the check. |

## Workload

One data set and offered load for every profile, so latency differences come from topology. P3 splits load evenly across both serving sites. After a node or site loss the survivors carry the full steady load.

| Dimension | Target | Owner |
| --- | --- | --- |
| Users | 1 000 registered, 300 active in any 10 min | Pending · C8 |
| Organizations | 20: one of 500 members, the rest ≤ 50. 200 collections. Groups enabled. | Pending · C8 |
| Sync cohorts | **S-personal** 80 %: no organization, 300 ciphers. **S-org** 15 %: 2 confirmed organizations, 300 ciphers. **S-large** 5 %: member of the 500-member organization, 2 000 ciphers. One 10 000-cipher vault as a functional check. About 400 000 ciphers in total. | Pending · C8 |
| Attachments and file Sends | On 5 % of ciphers, plus 500 live file Sends. **F-small** 90 %: ≤ 1 MB. **F-large** 10 %: 10 MB. One 500 MB transfer per run as a functional check. | Pending |
| Concurrent sockets | 1 500 authenticated, 20 anonymous | Pending |
| Steady offered rate | 50 req/s: light reads 35, sync 5, writes 5, refresh 2, login 1, reserve 0.5, upload 0.5, download grant 0.5, application-served download 0.5. In addition one 1 000-item import per minute. | Pending |
| Peak | 150 req/s for 10 min, same mix | Pending |
| Reconnect surge | Generated by the load tool, not by client behaviour: 1 500 upgrades and 1 500 syncs spread over 60 s (25 + 25 per second) on top of the steady rate | Pending |
| Run length | 5 min warm-up, then 30 min measured | Pending |

The surge tests server capacity. How fast real clients return is N3.

## Latency budgets

Milliseconds, p95 / p99, measured at ingress over successful requests at the steady rate, per cohort. Budgets exclude client network and identity provider time.

| Operation class (FND-01 column) | P1 | P2 | P3 at writer site | P3 at remote site | Owner |
| --- | --- | --- | --- | --- | --- |
| Light read: revision date (Read) | 50 / 150 | 50 / 150 | 50 / 150 | 200 / 300 | Pending · C9 |
| Sync, S-personal (Read) | 400 / 1 000 | 400 / 1 000 | 400 / 1 000 | 1 250 / 1 850 | Pending · C9 |
| Sync, S-org (Read) | 450 / 1 100 | 450 / 1 100 | 450 / 1 100 | 1 450 / 2 100 | Pending · C9 |
| Sync, S-large (Read) | 1 500 / 3 000 | 1 500 / 3 000 | 1 500 / 3 000 | 2 500 / 4 000 | Pending · C9 |
| Single cipher edit (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9, C12, C13 |
| Password login token (Write) | 300 / 800 | 400 / 1 000 | 400 / 1 000 | 1 000 / 1 600 | Pending · C9 |
| Token refresh (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9 |
| Import, 1 000 items (Write) | 5 000 / 10 000 | 5 100 / 10 100 | 5 100 / 10 100 | 5 200 / 10 200, writer-local only until NET-05 shows a path that fits | Pending · C9, C13 |
| Reserve, download grant (Reserve, Grant) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9, C13 |
| Upload, F-small (Upload) | 500 / 1 500 | 700 / 1 800 | 700 / 1 800 | 1 100 / 2 200 | Pending · C6, C9 |
| Upload, F-large (Upload) | 2 000 / 5 000 | 3 000 / 6 000 | 3 000 / 6 000 | 3 400 / 6 400 | Pending · C6, C9 |
| Download first byte, application-served (Bytes) | 200 / 500 | 200 / 500 | 200 / 500 | 300 / 600 | Pending |

- **P0:** no absolute budget. Each class stays within 1.10 × p95 and 1.15 × p99 of the pinned baseline on the same hardware and data.
- **Strict rule:** P2 and the P3 writer site add one 40 ms round trip per commit that waits for the remote copy. Operations that commit several times wait several times.
- **P3 remote column** is the writer-site budget plus 40 ms per sequential SQL round trip. The counts are in the [check below](#check-against-the-measured-counts). Where they exceed what the budget leaves, the budget or the query path changes before qualification.
- **P3 remote import** makes five round trips per item inside the transaction: one insert, three reads and one delete (`src/api/core/ciphers.rs:941-968`, `src/db/models/cipher.rs:579-581`). Revision updates are deferred and written once after commit (`src/db/mod.rs:363-394`). 1 000 items make 9 + 5 × 1 000 = 5 009 round trips (measured, DB-01), a floor of 200.360 s at 40 ms, so that path is not qualified. Batching cannot fix this column: the nine fixed exchanges alone take 360 ms, and the column leaves 100 ms, room for two. Imports run next to the writer. Batching or removing statements per item helps the writer-local budget only, and batching the insert alone is not enough there.
- **Presigned downloads** go straight to storage and are measured there by FIL-05, not at ingress.
- **Peak and surge:** budgets × 1.5. **After a loss:** budgets hold again within 5 min of the row's API deadline, for columns that are S in its FND-01 cell.
- If P3 remote execution misses its column, qualify ingress-only forwarding against the P2 column plus 40 ms and keep REL-03 open.

### Check against the measured counts

**Measured, DB-01** means: round trips counted between one server and one PostgreSQL on the same machine (loopback), on a connection that has run the request before, with mail, push and events off. These are counts, not latencies. **Waits** are commits that would wait for a synchronous standby. They are estimates from PostgreSQL completion tags. No standby took part. Ingress latency has not been measured, so "met" below means only that the round trips fit.

**Remote site (P3).** Needed is the count × 40 ms. Left is the remote budget minus the writer-site budget. It is the same at p95 and p99.

| Class | Assumed | Measured | Needed (ms) | Left (ms) | Result |
| --- | --- | --- | --- | --- | --- |
| Light read | 3 | 3 | 120 | 200 − 50 = 150 | Met, 30 left |
| Sync, S-personal | 21 | 23 | 920 | 1 250 − 400 = 850 | **Not met, +70** |
| Sync, S-org | 25 | 27 | 1 080 | 1 450 − 450 = 1 000 | **Not met, +80** |
| Sync, S-large, member | 23 | 25 | 1 000 | 2 500 − 1 500 = 1 000 | Met, 0 left |
| Sync, S-large, owner | 23 | 26 | 1 040 | 1 000 | **Not met, +40** |
| Edit, own item | 10 | 20 | 800 | 650 − 250 = 400 | **Not met, +400** |
| Compound edit: own item, with another folder and favorite | 10 | 26 | 1 040 | 400 | **Not met, +640** |
| Create, own item | 10 | 18 | 720 | 400 | **Not met, +320** |
| Password login, known / new device | 15 | 8 / 9 | 320 / 360 | 1 000 − 400 = 600 | Met, 240 left |
| Token refresh | 10 | 5 | 200 | 650 − 250 = 400 | Met, 200 left |
| Reserve, attachment | 10 | 13 | 520 | 650 − 250 = 400 | **Not met, +120** |
| Reserve, file Send | 10 | 7 | 280 | 400 | Met, 120 left |
| Grant, attachment / file Send | 10 | 6 / 5 | 240 / 200 | 400 | Met, 160 left |
| Upload, attachment / file Send | 10 | 8 / 7 | 320 / 280 | 1 100 − 700 = 400, F-large the same | Met, 80 left |
| Download, application-served | 2 | 0 | 0 | 300 − 200 = 100 | Met, 100 left |
| Import, 1 000 items | 1 per item | 5 009 | 200 360 | 5 200 − 5 100 = 100 | **Not met, +200 260** |

**P2 and P3 writer site.** Needed is the waits × 40 ms. Left is the P2 budget minus the P1 budget.

| Class | Waits (estimate) | Needed (ms) | Left, p95 / p99 (ms) | Result |
| --- | --- | --- | --- | --- |
| Edit or create, own item | 5 | 200 | 100 / 200 | **Not met at p95, +100.** p99: 0 left. |
| Compound edit: own item, with another folder and favorite | 9 | 360 | 100 / 200 | **Not met at p95 and p99, +260 / +160** |
| Password login, known device | 1 | 40 | 100 / 200 | Met, 60 left at p95 |
| Password login, new device | 2 | 80 | 100 / 200 | Met, 20 left at p95 |
| Token refresh | 2 | 80 | 100 / 200 | Met, 20 left at p95 |
| Reserve, attachment or file Send | 2 | 80 | 100 / 200 | Met, 20 left at p95 |
| Grant, file Send | 3 | 120 | 100 / 200 | **Not met at p95, +20.** p99: 80 left. |
| Upload, F-small, file Send (an attachment has 0) | 1 | 40 | 200 / 300, shared with the remote object copy | Met for SQL |
| Import, 1 000 items | 2 | 80 | 100 / 100 | Met, 20 left. See the next paragraph. |

**In-site round trips.** At the 1 ms in-site limit, an import of 1 000 items needs 5 009 ms. That is the whole P1 budget before any other work: **not met at p95, +9**. The p99 of 10 000 leaves 4 991 ms. In P2 and at the P3 writer site, 5 009 ms plus 80 ms of estimated strict waits is 5 089 ms. That model leaves 11 ms at p95 and 5 011 ms at p99 for all other work. Every other class above needs at most 27 ms of round trips.

**Remote edits carry both overruns.** The remote budget contains the writer-site budget, so the two add up:

| Operation | Remote round trips | Writer-site waits, p95 / p99 | Total overrun, p95 / p99 (ms) |
| --- | --- | --- | --- |
| Edit, own item | +400 | +100 / 0 | +500 / +400 |
| Create, own item | +320 | +100 / 0 | +420 / +320 |
| Compound edit | +640 | +260 / +160 | +900 / +800 |

**Shared items have no class.** An edit by an owner makes 28 + 2 × E round trips with 3 + 2 × E waits (measured, DB-01, for 2 and 11 members). E is the number of recipient entries: members with direct access plus members with access through a group. A member in both lists counts twice. For E = 500, DB-01 calculates 1 028 round trips and 1 003 waits: about 1 s within a site, 40 s of waits under the strict rule and 41 s of round trips from the remote site.

### Options for budgets that are not met

**What a transaction would change.** DB-04 is required to write deduplicated revisions in the same transaction as the data, in a stable order. DB-06 protects compound edits. Neither has an acceptance criterion for one set-based statement, for batched import statements, for one wait per file Send grant, or for a number of round trips. This page proposes these as acceptance additions, to be measured again after implementation.

The estimates below assume one transaction per operation with one revision statement. They take the sequence that DB-01 recorded, remove all revision updates but one, and add two exchanges for `BEGIN` and `COMMIT`. They are not measured.

| Operation | Round trips now | Estimate | Over the 10 that the remote budget leaves room for | Waits now | Estimate |
| --- | --- | --- | --- | --- | --- |
| Edit, own item | 20 | 20 − 4 + 1 + 2 = 19 | 9 | 5 | 1 |
| Create, own item | 18 | 18 − 4 + 1 + 2 = 17 | 7 | 5 | 1 |
| Compound edit | 26 | 26 − 5 + 1 + 2 = 24 | 14 | 9 | 1 |
| Edit, shared item | 28 + 2 × E | 28 + 2 × E − (2 × E + 2) + 1 + 2 = 29 | 19 | 3 + 2 × E | 1 |
| Reserve, attachment | 13 | 13 + 2 = 15 | 5 | 2 | 1 |
| Grant, file Send | 5 | 5 − 2 + 1 + 2 = 6 | None | 3 | 1 |

An attachment reservation already has one revision update, so deduplication saves nothing there. Its two extra exchanges come from the assumed transaction. The grant of a file Send must keep its guarded update of the access limit.

So one transaction per operation would solve the estimated **waits**. It does not bring a remote edit, create or attachment reservation to 10 round trips. That needs further work, for which no package exists. This page calls it a **proposed write-path reduction**, and the same for sync a **proposed sync reduction**. Neither has an ID.

**What raising would take.** Headroom rule: the base budget + the measured count × 40 ms + 40 ms, one round trip. The base is the P1 budget for the writer site, and the writer-site budget for the remote site. Milliseconds, p95 / p99:

| Operation | Writer site | Remote site, with the current writer-site budget met | Remote site, with both raised |
| --- | --- | --- | --- |
| Edit, own item | 150 + 200 + 40 = 390 / 640 | 250 + 800 + 40 = 1 090 / 1 440 | 390 + 800 + 40 = 1 230 / 1 480 |
| Create, own item | 390 / 640 | 250 + 720 + 40 = 1 010 / 1 360 | 390 + 720 + 40 = 1 150 / 1 400 |
| Compound edit | 150 + 360 + 40 = 550 / 800 | 250 + 1 040 + 40 = 1 330 / 1 680 | 550 + 1 040 + 40 = 1 630 / 1 880 |
| Reserve, attachment, as measured | Met | 250 + 520 + 40 = 810 / 1 160 | n/a |
| Reserve, attachment, in a transaction (estimate) | Met | 250 + 600 + 40 = 890 / 1 240 | n/a |
| Grant, file Send | 150 + 120 + 40 = 310, p99 stays at 600 | Met | n/a |

**Compound edit is in scope** of the "Single cipher edit" row and fails both percentiles at both sites. One row has one budget, so a raise has to use the compound figures. Applying that cap to the whole row would give a plain edit 160 ms more writer allowance and 240 ms more remote allowance at each percentile than the plain-edit calculation with the current writer-site budget.

| Row | Overrun (ms) | (i) Raise the budget | (ii) Keep it, conditional on a reduction | (iii) Narrow the scope | Recommended, PROPOSED |
| --- | --- | --- | --- | --- | --- |
| Remote sync, S-personal | +70 | 400 + 920 + 40 = **1 360 / 1 960**. Cap increase 110. | At most 21 round trips, 2 fewer. Needs the proposed sync reduction. | Forward sync to the writer site. REL-03 stays open. | **(i)**, C9. The overrun is less than the two pool checks, and under 6 % of the budget. |
| Remote sync, S-org | +80 | 450 + 1 080 + 40 = **1 570 / 2 220**. Cap increase 120. | At most 25, 2 fewer. Same package. | As above | **(i)**, C9. The overrun is the two pool checks. |
| Remote sync, S-large, sized for an owner | +40 | 1 500 + 1 040 + 40 = **2 580 / 4 080**. Cap increase 80. | At most 25, 1 fewer for an owner. Same package. | Exclude owners from the cohort. Their sync then has no target. | **(i)**, C9. One budget covers members and owners. |
| Remote edit, create and compound edit | +400, +320 and +640 | **1 330 / 1 680** if the writer-site budget is met, **1 630 / 1 880** if both are raised | At most 10 round trips, from an estimated 19, 17 and 24. Needs the proposed write-path reduction. | Forward these writes to the writer site: 250 + 40 = 290 / 640. Needs the writer-site row below to be met. REL-03 stays open. | **(iii) as the initial deployment**, C9. The budgets stay as conditions of REL-03. The architecture starts long-distance deployments with forwarding near the writer, and no package for (ii) exists. |
| Remote reserve, attachment | +120 | **810 / 1 160**, or **890 / 1 240** in a transaction | At most 10 round trips, from 13 now or an estimated 15. Same proposed reduction. | As above, 290 / 640 | **(iii) as the initial deployment**, C9. Same reason. |
| Remote import | +200 260 | 5 100 + 200 360 = **205 460**, p99 **210 460**, before headroom. Not usable. | Not possible by batching: nine fixed exchanges take 360 ms, and 100 ms are left. | Writer-local imports | **(iii)**, C9. Reopen remote execution only after NET-05 demonstrates a path within the agreed remote budget, or after the owner approves a different remote budget. |
| P2 and P3 writer-site edit, create and compound edit | +100 at p95. Compound +260 / +160. | **550 / 800**, sized for a compound edit | One wait per operation: 150 + 40 = 190 / 440 | Claim the asynchronous SQL alternative only (C1). Site loss can then lose acknowledged writes. | **(ii)**, C13. One transaction per operation is estimated to remove the overrun for all three. |
| P2 and P3 writer-site grant, file Send | +20 at p95 | **310 / 600** | One wait: 150 + 40 = 190 / 440 | As above | **(ii)**, C13. Same reason. |
| P1, P2 and P3 writer-site import | +9 at p95 in P1 | Add 4 009 uncounted round trips at 1 ms: **9 009 / 14 009** in P1, 100 more in P2 | Batch or eliminate the statements per item, as a separately scoped deliverable | A lower limit of items per import, set by a test | **(ii)**, C13. If that work is deferred, (iii): a tested limit is easier to defend than 4 009 ms more on both caps. |
| Edit of a shared item, no class today | n/a | Add a class. Illustration at p95 for the extrapolated E = 500: 150 + 1 003 × 40 = 40 270. | Use the single cipher edit budget for every E, with one revision statement for all recipients | Exclude items with many recipients from the claim | **(ii)**, C12. A 40 s budget is not a service objective. The remote site follows the remote edit row. |

**REL-03 requires both sites to execute edits under load.** Forwarding qualifies only ingress at the remote site. So the initial deployment does not pass REL-03, and the gate stays open until local execution meets the budgets.

**DB-04 and DB-06 remain release prerequisites for correctness**, whichever option is chosen. Raising a budget removes only the dependency on additional latency reductions.

A constant number of round trips does not settle shared edits. The recipient lookup, lock contention and the work of the update still have to be qualified at cohort size.

Two ways to save round trips are named in DB-01 and chosen nowhere. Sharing one connection between guard and handler saves one per request. That alone leaves remote sync 30 ms over for S-personal and 40 ms over for S-org. Checking only connections that were idle saves two exchanges only where neither checkout is checked. Then all three sync budgets are met. A request could also meet a dead connection after a failover, so this is conditional on DB-07.

## Measurement definitions

A drill runs under the steady workload with mutations in progress and a ledger of attempted, acknowledged, ambiguous and rejected operations. Repeat each fault 5 times per profile. Every repetition must pass. All times use one synchronized drill clock. Clock starts are those of the objective tables.

| Objective | Start | Stop | Observed at | Pass |
| --- | --- | --- | --- | --- |
| SQL RPO | T0 | Recovered history compared with the ledger | Ledger and authoritative SQL | 0 acknowledged operations missing. Window variants: all acknowledged before T0 minus the window present, later losses listed. |
| File RPO | T0 | Ledger objects compared with the expected state at the recovery point | Ledger, SQL and file namespace | Every object matches its expected state. Window variants as SQL. Flagged and quarantined counts recorded. |
| Withdraw | Row's clock start | Routes withdrawn, last socket closed, first refused request | Affected ingress and replicas, probe inside the isolated side | ≤ target. Refusals retryable within 5 s. |
| Zero escape | Boundary B on the authoritative clock | End of drill | Isolated side's responses, new authority's SQL history, storage, mail and push doubles | 0 live responses, commits, upload completions, job effects or new mail and push submissions after B. Later delivery of submissions accepted before B is counted separately. The promotion timestamp is after D plus the allowance or after confirmed fencing. Exercised with a sync, an open SQL session, an upload using old credentials and a running worker in flight, and with each direction of an asymmetric link cut. |
| API restore | Row's clock start | Start of the first 30 s window in which a probe per column performs a real operation at 1 per second, reads it back, and ≥ 99 % succeed | Public origin | ≤ target. Config probe refused throughout in managed mode. |
| WS upgrade readiness | Row's clock start | Upgrade succeeds on both hubs | Test client | ≤ row's WS target |
| WS fresh hint, rows where Write is S | Row's clock start | Hint for a fresh commit received | Test client | ≤ row's WS target |
| WS degraded, rows where WS is D | Fault | End of the degraded period | Test clients and replica status | On replicas that stay admitted through the fault, existing sockets stay open and upgrades succeed. Sockets on a lost node or a withdrawn side are expected to drop and are judged by upgrade readiness and N3. Degraded status visible ≤ 10 s. Same-replica hints still arrive where Write is S. No hint is required while commits are fenced. Listener recovery is N2. |
| Push restore | Row's clock start | Exactly one submission for a fresh eligible commit | Push relay double | ≤ target |
| Blocked commits | Fault | Read and existing Bytes probes for unbroken success. Mutation probes for refusal. | Public origin | Reads and existing Bytes never fail. 0 mutations acknowledged before the operator declaration. |
| Strict rule restored | Qualifying copy at zero lag | First commit acknowledged under the strict rule | Database controller and ledger | ≤ 60 s, 0 failed requests. Resumption confirmed in the declaration record. |
| Single-site declaration | Fault | First mutation acknowledged at the remaining site | Operator record and ledger | ≤ 15 min. The complete record precedes the first acknowledgement. |
| Re-entry | Link and dependencies back | Replicas of the returned site admitted | Fleet report | ≤ target. A7 verified before admission. 0 claims by the returned site before admission, fresh claims only after. |
| Backup rebuild | Rebuild declared, cutoff T0 | Isolated environment opens expected vault items with expected permissions | Restored environment | ≤ 4 h. RPO as the window variants above. |
| N1 | Editor receives acknowledgement. Earlier receipts count as 0 s. | Frame received by a client on another replica | Test clients | p95, p99 and ratio over the measured window |
| N2 | Transport usable again | Last replica resubscribed. Last connected client holds R, committed during the gap. | Replica state and test clients | ≤ 30 s and ≤ 60 s, every client |
| N3 | Later of socket loss and WS restore | Client holds R | Test clients using recorded NET-01 timings | Every client ≤ 420 s |
| N4 | Approver receives acknowledgement | Requester's next status poll. After a gap, requester holds the approval. | Test clients on different replicas | 100 % of first polls approved. ≤ 60 s after a gap. |
| N5 | Each committed, rolled-back and self-originated change | End of window | Push relay double and test clients | Submissions per eligible commit ≤ 1 and only from the origin. 0 echoes. 0 frames or pushes for rollbacks. |
| J1, J2 | Fault, or workers becoming eligible | Another worker commits a claim with a higher generation | Job store, database time | ≤ target. After an authority change, no work under an earlier claim. |
| J3 | Old worker paused past its stop deadline, then resumed | End of drill | Job store, handler tables, mail and push doubles | 0 rows changed and 0 submissions by the old generation |
| J4, J5 | Scheduled instant, or end of outage | Claim commit | Job store | ≤ 60 s, one run per identity, at most one catch-up run |
| A1, A4 | Last successful verification | Last operation admitted without a newer one, across a restart | Isolated replica's access log | ≤ 120 s |
| A3 | Publication, then activation commit | All prepared or drained. Then last report of active. | Configuration store, fleet report, login and job probes | ≤ 120 s and ≤ 60 s. 0 prohibited logins or superseded-schedule runs after activation. |
| A5 | Rollout start | Last admitted replica on the old release | Fleet report, login and job probes | Compatible: ≤ 10 min. Otherwise 0 overlap and interruption ≤ 60 s. |
| A7 | Return of a replica or site, including one gone under 120 s | Its first admitted operation | Access log and verification record | Verification precedes every admission |
| Latency | Request received at ingress | Last response byte sent. For download first byte: first body byte sent. | Ingress access log, by class and cohort | p95 and p99 ≤ budget with ≥ 99.9 % success in the window |
| P0 comparison | As latency and start-to-ready | Same | Same host, baseline and candidate builds | Ratios ≤ 1.10 (p95, start) and 1.15 (p99) |

## Consistency checks

| Relation | Values | Holds because |
| --- | --- | --- |
| Worker stop < earliest takeover | 50 < 60, both from the last successful renewal | The old worker stops before a successor can exist, with 10 s for clock drift. The in-transaction check covers the rest. |
| Renewal attempts before the stop | 20, 40 < 50 | Two attempts. A third would land at 60 s. |
| Takeover ≥ lease + poll | 120 ≥ 60 + 30 | A lease must expire and be noticed after a silent worker loss. |
| Takeover after authority change | 120 = 60 + 60, 180 = 120 + 60 | Restore plus poll and margin. Earlier claims are void, so remaining lease time is irrelevant. |
| Authority expiry < earliest promotion | D − 2 s < D + 2 s, or confirmed fencing | Admission, claims and storage credentials share one deadline, so no side trusts itself after another writer can exist. LAB-02 records D, the allowance and the mechanism. |
| Fast failure < restore | 5 < 60 | Requests fail and retry instead of queueing through a failover. |
| WS restore ≤ earliest reconnect attempt | 10, 60 and 120 ≤ 120, with no margin at 120. **Fails** for 15 min, 30 min and 4 h. | Illustrative: assumes that the row's clock and the socket loss coincide. Says nothing about the upgrade or the sync. See [N3 by client class](#n3-by-client-class). |
| Gap recovery ≥ resubscribe | 60 ≥ 30 | Hints can only follow resubscription. |
| Socket-drop convergence ≥ its parts | 420 ≥ 30 + 300 + 60 | Detection, client delay, sync. Assumes that the single attempt and its sync succeed. |
| Policy age ≥ 2 pulls | 120 ≥ 2 × 30 | One lost pull never fences a healthy replica. |
| Isolation withdrawal ≤ policy age | 30 ≤ 120 | Authority loss fences first. Policy age is the backstop, and A7 covers short outages. |
| Forced failover ≥ its steps | 900 ≥ 30 + 60 + 300 | Leaves about 8 min for the recovery-point check and the durability declaration. |
| Strict rule in commit budgets | P2 − P1 ≥ 40 × waits: holds for login, refresh, reserve, upload and import. **Fails** at p95 for edit and create (100 < 200) and the grant of a file Send (100 < 120), and at both for a compound edit (100 < 360, 200 < 360). | One inter-site round trip per commit that waits. See the [check](#check-against-the-measured-counts). |
| Remote column ≥ writer-site budget + round trips | **Fails** for S-personal (850 < 920), S-org (1 000 < 1 080), an owner in S-large (1 000 < 1 040), edit (400 < 800), create (400 < 720), compound edit (400 < 1 040), attachment reserve (400 < 520) and import (100 < 200 360). Holds for the rest. Same at p99. | Measured counts at 40 ms. See the [check](#check-against-the-measured-counts). |
| Forced-failover takeover | 16 min = 15 min + 60 s, 31 min = 30 min + 60 s | Workers become eligible with API restore, then poll and margin. |
| Two-site strict rule after a site loss | Mutations X until declared | One site cannot satisfy a two-site rule. RPO stays 0 for what was acknowledged. |

## Contestable targets

| ID | Proposed default | Alternative | Cost of the alternative |
| --- | --- | --- | --- |
| C1 | Strict remote acknowledgement, SQL RPO 0 in P2 and P3 | Asynchronous remote copy | Up to 30 s of acknowledged writes lost on site failure, including revocations. Gains about 40 ms per commit that waits, so an estimated 200 ms for an edit today. |
| C2 | Operator-driven forced failover: 15 min (P2), 30 min (P3 authority lost) | Automatic cross-site promotion in ≤ 2 min | Needs third-site quorum and automated fencing of sessions and file credentials. A wrong election risks two histories. |
| C3 | 15 s authority check lapse, 30 s withdrawal, 120 s policy age | 5 s, 10 s and 60 s | Faster withdrawal. More false fences and socket drops on WAN jitter. |
| C4 | Socket-drop convergence ≤ 420 s | ≤ 120 s | Needs a client reconnect delay of at most 30 s (30 + 30 + 60). **Not achievable with stock web, extension and desktop clients:** source shows a wait of 120 to 300 s. Client changes are out of scope. Recommended: withdraw this alternative for them ([options](#n3-by-client-class)). |
| C5 | Lease 60 s, attempts at 20 and 40 s, stop at 50 s, takeover 120 s | Lease 15 s, attempts at 4 and 8 s, stop at 12 s, poll 15 s, takeover 45 s | Four times the renewal writes. Every brief stall above 12 s stops a worker. |
| C6 | File RPO 0: upload acknowledged only when durable in every required copy | Asynchronous object copy | Up to 15 min of completed uploads lost on site failure. Gains upload latency and a wider choice of storage products. |
| C7 | Backup rebuild: SQL ≤ 5 min, files ≤ 1 h, restore ≤ 4 h | 1 min, 5 min and 1 h | Continuous object backup and a warm restore environment. |
| C8 | 1 000 users, about 400 000 ciphers, 50 req/s | 10 000 users, 500 req/s | Larger lab, connection budget and re-derived sync budgets. Claims cover only the tested size. |
| C9 | P3 remote site budgets are additive: sync 1 250 / 1 850 (S-personal), 1 450 / 2 100 (S-org) and 2 500 / 4 000 ms (S-large), edits 650 / 1 000 ms, import writer-local. **Not met** for sync (+70, +80 and +40 ms for an owner), edit (+400), create (+320), compound edit (+640), attachment reserve (+120) and import (+200 260). Recommended: raise sync to 1 360 / 1 960, 1 570 / 2 220 and 2 580 / 4 080 ms. Keep the edit and reserve budgets as conditions of REL-03, and start with writer-near forwarding for these writes. Keep imports writer-local. | Parity with P2 (400 / 1 000 ms for S-personal). Or the other [options](#options-for-budgets-that-are-not-met) per row, such as edits at 1 330 / 1 680 ms, sized for a compound edit. | Parity is unreachable at 40 ms without reducing sync to about one round trip. With forwarding, REL-03 stays open, as it requires both sites to execute edits under load. |
| C10 | After losing one of two data-bearing sites, an operator may declare single-site durability within 15 min, with a recorded recovery point and review within 24 h | Mutations stay X until the second site's copy is back | No window without a cross-site copy. Write outage lasts as long as the site repair, possibly days. |
| C11 | N3 is scoped by trigger ([option A](#n3-by-client-class)): a server-side part for rows that admit clients and define a WS restore deadline, 420 s for web, extension and desktop clients whose scheduled attempt and sync succeed, and 60 s from the next trigger otherwise, including idle devices, CLI, Android and iOS. C2's 15 min and 30 min stay. **Not applied until approved.** | The current rule: 420 s for every client | Requires a demonstrated recovery mechanism for every supported cohort and fault, including P1 rebuild. None is known without client changes. Earlier promotion (C2 alternative) is one dependency where applicable. |
| C12 | An edit of a shared item uses the single cipher edit budget, whatever the number of recipients. Conditional on one revision statement for all recipients in one transaction, and on a test at cohort size that covers recipient lookup, lock contention and the update. | A separate class, or a limit on recipients | The separate class would be about 40 s at p95 for 500 recipients under the strict rule (extrapolated). A limit leaves large organizations without a target. |
| C13 | Budgets not met outside the remote column stay as they are: edit, create, compound edit and file Send grant in P2 and at the P3 writer site, and import. Conditional on one wait per operation, on fewer statements per imported item, and on measured success at ingress under the existing peak, surge and post-loss rules. If the import work is deferred: a tested lower item limit. | Raise them: edit 550 / 800 ms, sized for a compound edit (390 / 640 covers only a plain edit or create), file Send grant 310 / 600 ms, import 9 009 / 14 009 ms in P1 | Removes the dependency on additional latency reductions. DB-04 and DB-06 remain release prerequisites for correctness. Users may wait longer for operations that commit more often than they need to. |

## Decisions for other packages

This page resolves the FND-01 open decision assigned to FND-02.

| Package | What it takes from here |
| --- | --- |
| DB-01 | Done. Its counts replace the assumptions in the [check](#check-against-the-measured-counts). |
| DB-04 | **Proposed acceptance additions:** one revision statement for all recipients (C12), and new counts of round trips and waits for each class after implementation. |
| DB-06 | **Proposed acceptance additions:** one wait per edit, create, compound edit and file Send grant (C13), keeping the guarded update of the Send access limit. New counts after implementation. |
| NET-05 | Compare forwarding with local execution for edits, creates, compound edits, attachment reservations and sync at the remote site. Remote import stays closed until a path within the agreed remote budget is demonstrated. |
| No package yet | **Unassigned.** The proposed write-path reduction: at most 10 round trips for a remote edit, create, compound edit or attachment reservation. The proposed sync reduction, only if the owner keeps the sync budgets. Fewer statements per imported item, for the writer-local budget. |
| DB-07 | The [cold-connection counts](#withdrawal-and-restore-objectives) as an input to restore deadlines. Writer restore 60 s (120 s in P3). Fast failure split 2 s + 2 s + reply within 5 s, including in-flight requests. Ambiguous outcomes listed, never replayed. |
| FIL-05 | Required object copies per profile, completed-upload definition, expected state at the recovery point, 15 min asynchronous window, old signed URLs and presigned download latency |
| LAB-02, DB-07, FIL-05, OBS-01 | Prove the clock-error allowance and the fence across open SQL sessions, uploads in flight and running workers. Retain the old writer's evidence so that a commit absent from the promoted history is observable. |
| OBS-01 | The [measurement definitions](#measurement-definitions) are the objectives to map. Thresholds: lag 5 s, authority check lapse 15 s, withdrawal 30 s, policy age 120 s, lease 60 s. |
| BUS-05, CFG-08 | Measure N1–N5 at the client under each row's target and clock. BUS-05 is accountable for recovery of pending approvals in web, extension and desktop clients under N4. |
| JOB-04 to JOB-06 | J0 to J5. Claims void after an authority change. Stop rule for external submissions. Worker eligibility follows API restore. |
| AVL-03 to AVL-05 | Zero-escape rule, withdrawal deadlines, 5 s retryable errors, A1, A4, A7. Any stale-tolerant class needs owner approval. |
| CFG-09 | A3: drain before activation, zero admissions under superseded restrictions |
| NET-01 | Done from client source. Its findings are in [N3 by client class](#n3-by-client-class). |
| NET-03, LAB-01 | Test the pinned running clients: detection, the single attempt and its failure, the upgrade, the device holding R, idle disconnect and extension worker restart. Supply the evidence for N4 to BUS-05. |
| LAB-01 to LAB-04 | Workload and cohorts, repetition count, backup rebuild clock, re-entry deadlines |
| LAB-02 | Record the authority deadline D, the clock-error allowance and whether promotion waits for D or for positive fencing. The two-site layout cannot exercise "passive site, required copies remain". Placement may change, the acknowledgement rule may not. |
| LAB-07 | P3 remote-site column and the ingress-only fallback rule |
| ISO-01 | Historical viewing age stays 0 unless it sets and justifies another value |

## Acceptance traceability

| FND-02 clause | Section |
| --- | --- |
| Numeric SQL and file RPO | [Recovery point objectives](#recovery-point-objectives) and [asynchronous alternatives](#asynchronous-alternatives) |
| RTO per failure | [Withdrawal and restore objectives](#withdrawal-and-restore-objectives) |
| Notification convergence time | [Notification convergence](#notification-convergence) |
| Job takeover time | [Job takeover](#job-takeover) |
| Allowed policy age | [Policy and configuration age](#policy-and-configuration-age) |
| Workload sizes | [Workload](#workload) |
| p95/p99 budgets | [Latency budgets](#latency-budgets) |
| For each reference profile | [Profiles](#profiles-and-fixed-assumptions) and [applicability](#applicability) |
| Missing targets block its release | Release rule at the top and the Owner column. No applicable cell is blank. |
| Testable and mutually achievable | [Measurement definitions](#measurement-definitions) and [consistency checks](#consistency-checks) |
