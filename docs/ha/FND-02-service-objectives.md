# FND-02 · Measurable service objectives

[Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture) · [Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-02-set-measurable-service-objectives) · [Failure contracts](FND-01-failure-contracts.md) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

**Status: PROPOSED.** Every number below is a product decision for the repository owner. The **Owner** column reads `Pending` until approved. `Pending · Cn` marks a target listed under [contestable targets](#contestable-targets). Defaults are chosen so DB-07, FIL-05, OBS-01 and the LAB drills can proceed. A profile whose row is still `Pending` at its gate cannot be released. No target here has been measured and no gate is claimed.

Terms, loss rows, columns (Read … Jobs) and cell values (S, D, X, U) are those of [FND-01](FND-01-failure-contracts.md#failure-matrix). This page adds numbers to those cells and never widens one.

## Profiles and fixed assumptions

| ID | Profile (FND-01 row) | Gate | Reference acknowledgement rule | Assumed data placement (LAB-02 owns the final layout) |
| --- | --- | --- | --- | --- |
| P0 | Standalone | REL-00 | Local handler success, unchanged | One process, any supported backend. Baseline only. |
| P1 | One site | REL-01 | Commit durable on the writer and one in-site synchronous standby | 3 application replicas on distinct hosts, 3 database members, shared file namespace with in-site redundancy |
| P2 | Active-passive | REL-02 | **Strict:** commit durable at A and at one member in B before acknowledgement | 2 application replicas and 2 database members per site, file namespace durable at both sites |
| P3 | Active-active | REL-03 | **Strict:** commit durable at the writer site and at least one other data-bearing site | 2 serving sites with 2 replicas each, 3 data-bearing sites, one writer, one coherent file namespace |

| Constant | Value | Source |
| --- | --- | --- |
| Server WebSocket ping | 15 s | `WS_PING_INTERVAL` (`src/api/notifications.rs:49`) |
| Server closes a silent socket after | 30 s | `WS_CLIENT_TIMEOUT` (`src/api/notifications.rs:54`) |
| Scheduler poll | 30 s | `JOB_POLL_INTERVAL_MS` default (`src/config.rs:596`) |
| Pool acquisition wait, baseline default | 30 s | `DATABASE_TIMEOUT` default (`src/config.rs:829`) |
| Inter-site round trip used for budgets | 40 ms, in-site ≤ 1 ms | Architecture sync example (ten round trips ≈ 400 ms) |
| Client detects a dead server within | 30 s | **Assumption:** SignalR client default server timeout. NET-01 must record it per client. |
| Client socket reconnect delay | up to 300 s | **Assumption:** official clients back off for minutes. NET-01 must record it per client. |

## Recovery point objectives

The reference goal is **zero loss of acknowledged vault writes and completed uploads through supported failures** (FND-01 cells S, D or X). SQL and file loss are counted separately. RPO is a count of lost acknowledged operations, with 0 required, or a time window where stated.

| Profile | Loss (FND-01 row) | SQL RPO | File RPO | Owner | Rationale |
| --- | --- | --- | --- | --- | --- |
| P0 | Any | No HA claim. Same durability as baseline. | Same as baseline | Pending | Compatibility baseline. Loss on host failure is the operator's backup policy. |
| P1 | Node, Bus | 0 | 0 | Pending | No data-bearing member is lost. |
| P1 | Writer | 0 | 0 | Pending | Synchronous in-site standby holds every acknowledged commit. |
| P1 | Files | 0 | 0 | Pending | Upload and Delete are fenced (X), so no completion is acknowledged without durable bytes. |
| P1 | Site | ≤ 5 min | ≤ 1 h | Pending · C7 | Cell is U. Only the backup restore objective applies. |
| P2 | Node at active, Writer, Bus, Files | 0 | 0 | Pending | As P1. |
| P2 | Active site | 0 | 0 | Pending · C1, C6 | Strict rule: B already holds the acknowledged SQL history and completed objects. |
| P2 | Passive site (both rows) | 0 | 0 | Pending · C1 | Commits and completions pause rather than acknowledge without the required copy. |
| P3 | Node, Writer, Bus, Files | 0 | 0 | Pending | As P1. |
| P3 | Site (all three rows) | 0 | 0 | Pending · C1, C6 | A surviving data-bearing site holds the acknowledged history, or the service is fenced. |
| P1–P3 | Rebuild from backup | ≤ 5 min | ≤ 1 h | Pending · C7 | Continuous log archive. Versioned object backup runs at a longer interval. |

Rules that make the zero targets testable:

- **Completed upload** means the upload request was acknowledged. Acknowledge only after the bytes are durable in every copy the profile requires and the SQL completion is committed. A reservation alone is not a completed upload.
- **Ambiguous operations** (reply lost) are excluded from the loss count but must be enumerated. Each must be wholly present or wholly absent after recovery.
- **Joint recovery point.** After recovery, every acknowledged upload referenced by the recovered SQL history has readable bytes. In a backup rebuild, rows newer than the file recovery point are flagged unresolved and never served as present.
- **Never relax automatically.** Loss of a required copy moves the profile to the FND-01 "SQL commits blocked" row. It does not silently become the asynchronous alternative.

### Asynchronous alternatives

Not the reference. A deployment using either is labelled asynchronous in its support claim and carries the window below.

| Alternative | Declared loss window | What can be lost | Cost avoided | Owner |
| --- | --- | --- | --- | --- |
| SQL: in-site synchronous, remote asynchronous | ≤ 30 s of acknowledged commits on forced remote promotion. Steady replication lag target p99 ≤ 5 s. | Any acknowledged Write inside the window, **including revocations, rotations and Send access counts** | One inter-site round trip per commit. Passive-site loss no longer blocks writes. | Pending · C1 |
| Files: asynchronous cross-site copy | ≤ 15 min of completed uploads | Bytes of acknowledged uploads. Their SQL rows survive and are flagged unresolved. | Upload acknowledgement no longer waits for the remote copy. | Pending · C6 |

Promotion inside a loss window still needs the explicit loss decision required by FND-01, with the list of lost or possibly lost operations recorded first.

## Recovery time objectives

All times run from fault injection. **Fence** is the deadline for the affected side to reach its FND-01 cell (X or D) and for new requests to fail fast. **Restore** is the deadline for the listed columns to be S again at the public origin. Restore of an external dependency itself (storage, WAN) is outside the clock where noted.

| Profile | Loss (FND-01 row) | Fence ≤ | Restore ≤ | Mode | Owner | Rationale |
| --- | --- | --- | --- | --- | --- | --- |
| P0 | Any | n/a | Start-to-ready ≤ 1.10 × baseline | Manual | Pending | No HA claim. Extraction must not slow restart. |
| P1 | Node | n/a | HTTP 10 s. Survivors accept socket upgrades 10 s. | Automatic | Pending | Ingress check every 2 s, 3 failures, plus drain. |
| P1 | Writer | 10 s | All columns 60 s | Automatic | Pending | Controller lease expiry, one promotion, pool retirement. |
| P1 | Site | n/a | 4 h by backup restore | Operator | Pending · C7 | Cell is U. Disaster recovery only. |
| P1 | Bus | 10 s (WS shown degraded) | API 0 s, no interruption. Listeners resubscribed 30 s after transport returns. | Automatic | Pending | Bus loss must not affect commits. |
| P1 | Files | 30 s | SQL-only columns 0 s. File columns 5 min after storage returns. | Automatic after verification | Pending | Namespace and version checks precede admission. |
| P2 | Node at active, Bus, Files | as P1 | as P1 | as P1 | Pending | Same mechanisms. |
| P2 | Writer (A survives, in-site candidate) | 10 s | All columns 60 s | Automatic | Pending | In-site promotion. With no in-site candidate, use the Active site row. |
| P2 | Active site, forced | 30 s at A | All columns at B 15 min | Operator | Pending · C2 | Fence A, verify recovery point, promote once, admission checks. |
| P2 | Active site, planned switchover | n/a | Write pause 60 s, no socket pause beyond reconnect | Operator | Pending | Drained promotion with zero lag. |
| P2 | Passive site, required copies remain | n/a | 0 s, no interruption | Automatic | Pending | Cell is S throughout. |
| P2 | Passive site, SQL commits blocked | 10 s | Read 0 s. Mutations 15 min by operator decision. | Operator | Pending · C1 | Restore the copy, or record a durability downgrade and relabel the profile. |
| P3 | Node, Bus, Files | as P1 | as P1 | as P1 | Pending | Same mechanisms. |
| P3 | Writer | 10 s | All columns 120 s | Automatic | Pending | Election may cross sites. |
| P3 | Site, authority and required copies remain | 30 s at the lost side | Survivor HTTP 60 s. 120 s if the lost site held the writer. | Automatic | Pending | Route withdrawal plus, if needed, one election. |
| P3 | Site, authority remains, SQL commits blocked | 10 s | Read 0 s. Mutations 15 min by operator decision. | Operator | Pending · C1 | As the P2 blocked row. |
| P3 | Site, authority lost | 30 s | All columns 30 min | Operator | Pending · C2 | No safe automatic election exists. |
| P2, P3 | Any isolated side | 30 s | Re-entry only after admission checks | Automatic fence | Pending · C3 | Three missed 5 s authority checks, then close sockets and withdraw. |

Fast failure: while a column is X, a request returns a retryable service error within **5 s** and never a credential rejection. This bounds pool waits in HA profiles (baseline default stays 30 s in P0). Stale-read exposure on an isolated side is at most the 30 s fence deadline. Mutations on an isolated former writer are never acknowledged under the strict rule.

## Notification convergence

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| N1 | Live hint, device on another replica or site | p95 ≤ 1 s, p99 ≤ 3 s after acknowledgement. ≥ 99.9 % of hints delivered in a fault-free window. | Pending | One `NOTIFY` hop and a local socket write. Best effort, so a ratio is stated. |
| N2 | Gap recovery for connected sockets | Every replica resubscribed ≤ 30 s, every connected device at the current revision ≤ 60 s, after transport is usable again | Pending | Detect gap, resubscribe, send a refresh hint. No replay assumed. |
| N3 | Device whose socket dropped | Current revision ≤ 60 s after its socket is re-established. End to end ≤ 6 min after survivors accept upgrades. | Pending · C4 | Bounded by the assumed 300 s client reconnect delay, which the server cannot shorten. |
| N4 | Pending device approval | Approval status readable on any admitted replica at commit. Socket delivery per N1 and N2. | Pending | Status polling is an authoritative Read, independent of the bus. |
| N5 | Duplicate effects | 0 duplicate pushes, 0 echoes to the acting device, 0 events for rolled-back changes | Pending | FND-01 Push and WS contracts. |

## Job takeover

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| J0 | Lease parameters | Lease 60 s, renew every 20 s, worker stops external effects 50 s after its last successful renewal | Pending · C5 | Two renewal retries fit in one lease. |
| J1 | Takeover after worker or node loss | New committed claim with a higher generation ≤ 120 s | Pending · C5 | Lease 60 s + poll 30 s + 30 s margin. |
| J2 | Takeover after writer loss | ≤ 180 s where the writer restores in-site (P1, P2). In P2 forced failover ≤ 120 s after workers are admitted at B. ≤ 240 s in P3. | Pending | Writer restore plus J1. Fresh claims are required after recovery. |
| J3 | Stale worker | 0 accepted progress, completion or handler writes from a superseded generation | Pending | FND-01 lease and generation fence. |
| J4 | Start lag without faults | Due run claimed ≤ 60 s after its scheduled instant. Exactly one run per job, instant and partition. | Pending | Two poll intervals. |
| J5 | Missed runs after an outage | At most one catch-up run per cleanup job. Emergency timeouts evaluated before reminders. | Pending | Coalescing rule from the architecture. |

J2 holds with the bus down because claims are polled, not pushed.

## Policy and configuration age

| ID | Objective | Target | Applies | Owner | Rationale |
| --- | --- | --- | --- | --- | --- |
| A1 | Maximum policy age | 120 s since the last successful verification of the active revision. Past it, the replica fences every column. | Distributed mode | Pending · C3 | Two missed 30 s pulls plus margin. No stale-tolerant operation class exists until AVL-01 proposes one. |
| A2 | Periodic pull | Every 30 s, also on startup and reconnect | Distributed mode | Pending | Convergence must not depend on hints. |
| A3 | Activation convergence | All admitted replicas report the new active revision ≤ 60 s after activation, with or without the hint. Others are drained. | Distributed mode | Pending | Two pull intervals. |
| A4 | Restart | Age and original expiry survive restart. 0 operations admitted on expired policy. | Distributed mode | Pending | AVL-05. |
| A5 | Managed release mismatch | 0 admitted replicas with a differing global fingerprint outside a declared rollout. Rollout overlap ≤ 10 min. A returning site with another release is never admitted. | Managed mode (REL-01 to REL-03) | Pending | Immutable policy has no authority to go stale against, so mismatch is bounded instead of age. |
| A6 | Historical viewing age | 0 (disabled) | All | Pending | REL-05 and ISO-01 own any non-zero window. |

## Workload

One data set and load for every profile, so latency differences come from topology. P3 splits load evenly across both serving sites. After a node or site loss the survivors carry the full steady load.

| Dimension | Target | Owner |
| --- | --- | --- |
| Users | 1 000 registered, 300 active in any 10 min | Pending · C8 |
| Organizations | 20: one of 500 members, the rest ≤ 50. 200 collections. | Pending · C8 |
| Ciphers per vault (personal plus accessible) | Median 300, p95 2 000, one vault of 10 000. About 400 000 in total. | Pending · C8 |
| Attachments | On 5 % of ciphers. Median 200 KB, p95 10 MB. One 500 MB transfer per run as a functional check. | Pending |
| File Sends | 500 live, same size distribution | Pending |
| Concurrent sockets | 1 500 authenticated, 20 anonymous | Pending |
| Steady request rate | 50 req/s: light reads 35, sync 5, writes 5, refresh 2, login 1, file operations 1, plus 1 import of 1 000 items per minute | Pending |
| Peak | 150 req/s for 10 min, same mix | Pending |
| Reconnect storm | All sockets reconnect and sync within 60 s | Pending |
| Run length | 5 min warm-up, then 30 min measured | Pending |

## Latency budgets

Milliseconds, p95 / p99, measured at ingress over successful requests at the steady rate. Budgets exclude client network time and identity provider time.

| Operation class (FND-01 column) | P1 | P2 | P3 at writer site | P3 at remote site | Owner |
| --- | --- | --- | --- | --- | --- |
| Light read: revision date (Read) | 50 / 150 | 50 / 150 | 50 / 150 | 150 / 300 | Pending |
| Sync, 300-cipher vault (Read) | 400 / 1 000 | 400 / 1 000 | 400 / 1 000 | 900 / 1 800 | Pending · C9 |
| Sync, 2 000-cipher vault (Read) | 1 500 / 3 000 | 1 500 / 3 000 | 1 500 / 3 000 | 2 000 / 4 000 | Pending · C9 |
| Single cipher edit (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 400 / 800 | Pending |
| Password login token (Write) | 300 / 800 | 400 / 1 000 | 400 / 1 000 | 700 / 1 500 | Pending |
| Token refresh (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 400 / 800 | Pending |
| Import, 1 000 items (Write) | 5 000 / 10 000 | 5 000 / 10 000 | 5 000 / 10 000 | 6 000 / 12 000 | Pending |
| Attachment reserve, download grant (Reserve, Grant) | 150 / 400 | 250 / 600 | 250 / 600 | 400 / 800 | Pending |
| Upload, 10 MB (Upload) | 2 000 / 5 000 | 3 000 / 6 000 | 3 000 / 6 000 | 3 500 / 7 000 | Pending · C6 |
| Download first byte (Bytes) | 200 / 500 | 200 / 500 | 200 / 500 | 300 / 600 | Pending |

- **P0:** no absolute budget. Each class must stay within 1.10 × p95 and 1.15 × p99 of the pinned baseline on the same hardware and data set.
- **P2 and P3 writer site** add one 40 ms round trip per commit for the strict rule. **P3 remote site** adds about ten round trips to sync, as in the architecture example.
- **Peak:** budgets × 1.5. **Degraded:** budgets must hold again within 5 min of a node or site loss.
- If P3 remote execution misses its column, qualify ingress-only forwarding against the P2 column plus 40 ms and keep REL-03 open.

## Measurement definitions

A drill runs under the steady workload with mutations in progress and a ledger of attempted, acknowledged, ambiguous and rejected operations. Repeat each fault 5 times per profile. Every repetition must pass. Times use one synchronized clock source and fault injection is time zero unless stated.

| Objective | Start | Stop | Observed at | Pass |
| --- | --- | --- | --- | --- |
| SQL RPO | Last acknowledgement before the fault | Recovered history compared with the ledger | Client ledger and authoritative SQL after recovery | 0 acknowledged operations missing. Asynchronous: all missing ones acknowledged inside the window and listed. |
| File RPO | Last acknowledged upload before the fault | Each acknowledged object read back and checksummed | Client ledger and file namespace after recovery | 0 missing or mismatched objects. Asynchronous: inside the window and flagged. |
| Fence | Fault | Last request admitted by the affected side against its FND-01 cell | Affected replica's access log and a probe inside the isolated side | Last violating admission ≤ target. Error replies ≤ 5 s and retryable. |
| Restore | Fault | Start of the first 30 s window where an external probe at 1 req/s per column has ≥ 99 % success | Public origin | Stop − start ≤ target in all repetitions |
| Socket upgrade restore | Fault | First successful upgrade on both hubs | Public origin | ≤ target |
| N1 | Acknowledgement received by the editing device | Frame written to the other device's socket | Client ledger and receiving replica | p95, p99 and delivery ratio over the measured window |
| N2 | Transport usable again (bus restored or writer admitted) | Last replica resubscribed, then last connected device reports the current revision | Replica state and client revision checks | ≤ 30 s and ≤ 60 s |
| N3 | Device's socket re-established | Device reports the current revision | Client | ≤ 60 s. End to end recorded against the assumed client delay. |
| J1, J2 | Worker stop, or fault | Commit of a claim with a higher generation by another worker | Job store, database time | ≤ target |
| J3 | Old worker resumed after replacement | Its next commit attempt | Job store and handler tables | 0 rows changed by the old generation |
| J4 | Scheduled instant | Claim commit | Job store | ≤ 60 s and one run per identity |
| A1, A4 | Last successful verification | Last operation admitted without a newer verification, across a restart | Isolated replica's access log | ≤ 120 s |
| A3 | Activation commit | Last admitted replica reports the revision active | Configuration store and replica reports | ≤ 60 s, hint delivered and hint dropped |
| A5 | Rollout start | Last admitted replica on the old fingerprint | Fleet report | ≤ 10 min, and 0 outside a rollout |
| Latency | Request received at ingress | Last response byte sent | Ingress access log, by operation class | p95 and p99 ≤ budget with ≥ 99.9 % success in the window |
| P0 regression | As latency and start-to-ready | Same | Same host, baseline and candidate builds | Ratios ≤ 1.10 (p95, start) and 1.15 (p99) |

## Consistency checks

| Relation | Values | Holds because |
| --- | --- | --- |
| Takeover ≥ lease + poll | 120 ≥ 60 + 30 | A lease must expire and be noticed before anyone else may claim. |
| Worker self-stop < lease | 50 < 60 | The old worker stops external effects before a successor can exist. The in-transaction check covers the rest. |
| Isolation fence < lease | 30 < 60 | Request admission stops before any lease held by the isolated side can be taken over. |
| Lease ≥ in-site writer restore | 60 ≥ 60 | Leases cannot be renewed during failover, so all expire and fresh claims follow, as FND-01 requires. |
| Writer-loss takeover ≥ restore + takeover | 180 ≥ 60 + 120, 240 ≥ 120 + 120 | Claims need a writer. |
| Fast failure < restore | 5 < 60 | Requests fail and retry instead of queueing through a failover. |
| Node HTTP restore < client detection | 10 < 30 | A reconnecting client always finds an admitted survivor. |
| Gap recovery ≥ resubscribe | 60 ≥ 30 | Hints can only follow resubscription. |
| End-to-end convergence ≥ client delay + sync | 360 ≥ 300 + 60 | The server cannot shorten the client's reconnect delay. |
| Policy age ≥ 2 pulls | 120 ≥ 2 × 30 | One lost pull never fences a healthy replica. |
| Policy age < every operator restore | 120 < 900 | A site returning from a forced failover always holds expired policy and must re-verify before admission. |
| Fence ≤ policy age | 30 ≤ 120 | Authority loss fences first. Policy age is the backstop. |
| Forced failover ≥ its steps | 900 ≥ 30 fence + 60 promotion + 300 admission checks | Leaves about 8 min for the recovery-point check and loss decision. |
| Strict rule in write budgets | P2 write − P1 write ≥ 40 | Every strict commit waits one inter-site round trip. |
| Blocked commits never degrade RPO | RPO 0 on "SQL commits blocked" rows | Mutations are X until an operator decides. Matches FND-01. |

## Contestable targets

| ID | Proposed default | Alternative | Cost of the alternative |
| --- | --- | --- | --- |
| C1 | Strict remote acknowledgement, SQL RPO 0 in P2 and P3 | Asynchronous remote copy | Up to 30 s of acknowledged writes lost on site failure, including revocations. Gains about 40 ms per write and removes blocked commits on passive loss. |
| C2 | Operator-driven forced failover: 15 min (P2), 30 min (P3 authority lost) | Automatic cross-site promotion in ≤ 2 min | Needs third-site quorum and automated fencing of sessions and file credentials. A wrong election risks two histories. |
| C3 | 30 s isolation fence, 120 s policy age | 10 s fence, 60 s age | Less stale-read exposure. More false fences and socket drops on WAN jitter. |
| C4 | End-to-end notification convergence ≤ 6 min after a socket drop | Shorter | Not reachable without client changes, which are out of scope. Depends on NET-01 confirming the client delay. |
| C5 | Lease 60 s, takeover 120 s | Lease 15 s, takeover 45 s | Faster recovery of minute-level jobs. More renewal writes and spurious takeovers during a 60 s writer failover. |
| C6 | File RPO 0: upload acknowledged only when durable at every required site | Asynchronous object copy | Up to 15 min of completed uploads lost on site failure. Gains upload latency and a wider choice of storage products. |
| C7 | Backup rebuild: SQL ≤ 5 min, files ≤ 1 h, restore ≤ 4 h | Tighter, for example 1 min, 5 min, 1 h | Continuous object backup and a warm restore environment. |
| C8 | 1 000 users, about 400 000 ciphers, 50 req/s | 10 000 users, 500 req/s | Larger lab, connection budget and re-derived sync budgets. Support claims cover only the tested size. |
| C9 | P3 remote-site sync 900 / 1 800 ms | Parity with P2 (400 / 1 000 ms) | Remote execution cannot meet it at 40 ms. Forces ingress-only forwarding and leaves REL-03 open. |

## Decisions for other packages

This page resolves the FND-01 open decision assigned to FND-02 (recovery, interruption, convergence, takeover, policy age and workload latency budgets per profile).

| Package | What it takes from here |
| --- | --- |
| DB-07 | Writer restore 60 s (120 s in P3), fast failure 5 s as the pool-wait bound in HA profiles, SQL RPO 0, ambiguous operations enumerated |
| FIL-05 | File RPO 0 under the completed-upload definition, 15 min asynchronous window, joint recovery point rule, file columns readmitted 5 min after storage returns |
| OBS-01 | The [measurement definitions](#measurement-definitions) are the objectives to map. Thresholds: replication lag 5 s, fence 30 s, policy age 120 s, lease 60 s. |
| BUS-05, CFG-08 | N1 to N5. Convergence within 60 s without relying on hints or replay. |
| JOB-04, JOB-06 | J0 to J5, including takeover with the bus down |
| AVL-03, AVL-04, AVL-05 | Fence deadlines, 5 s retryable errors, policy age and restart rule. Any stale-tolerant operation class needs owner approval. |
| NET-01 | Confirm the two client timing assumptions. N3 and C4 change if they differ. |
| NET-05, LAB-07 | P3 remote-site column and the ingress-only fallback rule |
| LAB-01 to LAB-04 | Workload, repetition count, replica counts and the backup rebuild objectives. LAB-02 may change placement but not the acknowledgement rule. |
| ISO-01 | Historical viewing age stays 0 unless it sets and justifies another value |

## Acceptance traceability

| FND-02 clause | Section |
| --- | --- |
| Numeric SQL and file RPO | [Recovery point objectives](#recovery-point-objectives) and [asynchronous alternatives](#asynchronous-alternatives) |
| RTO per failure | [Recovery time objectives](#recovery-time-objectives) |
| Notification convergence time | [Notification convergence](#notification-convergence) |
| Job takeover time | [Job takeover](#job-takeover) |
| Allowed policy age | [Policy and configuration age](#policy-and-configuration-age) |
| Workload sizes | [Workload](#workload) |
| p95/p99 budgets | [Latency budgets](#latency-budgets) |
| For each reference profile | [Profiles](#profiles-and-fixed-assumptions). Every table carries P0 to P3 rows or columns. |
| Missing targets block its release | Status note above and the Owner column. No cell is blank. |
| Testable and mutually achievable | [Measurement definitions](#measurement-definitions) and [consistency checks](#consistency-checks) |
