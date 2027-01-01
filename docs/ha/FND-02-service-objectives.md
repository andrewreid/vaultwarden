# FND-02 · Measurable service objectives

[Architecture](https://github.com/andrewreid/vaultwarden/wiki/High-Availability-Architecture) · [Foundations](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-02-set-measurable-service-objectives) · [Failure contracts](FND-01-failure-contracts.md) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

**Status: PROPOSED.** Every number below is a product decision for the repository owner. The **Owner** column reads `Pending` until approved. `Pending · Cn` marks a target listed under [contestable targets](#contestable-targets). Defaults are chosen so DB-07, FIL-05, OBS-01 and the LAB drills can proceed. Nothing here has been measured and no gate is claimed.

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
| Sequential SQL round trips per sync | With groups enabled and including the request guard: at least 21 for a personal vault, 25 with two confirmed organizations, 23 with one | Reading of `src/auth.rs:705-712`, `src/db/models/user.rs:404-424`, `src/api/core/ciphers.rs:127-194`, `:2934-3033`. DB-01 must pin the count. |
| Client detects a dead server within | 30 s | **Assumption:** SignalR client default. NET-01 must record it per client. |
| Client socket reconnect delay | up to 300 s | **Assumption:** official clients back off for minutes. NET-01 must record it per client. |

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
| SQL: in-site synchronous, remote asynchronous | ≤ 30 s before T0. Steady lag target p99 ≤ 5 s. | Any acknowledged Write in the window, **including revocations, rotations and Send access counts** | One inter-site round trip per commit. Single-site loss no longer blocks writes. | Pending · C1 |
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

## Notification convergence

Delivery is counted at the intended client, against a fixed committed revision R or approval state.

| ID | Objective | Target | Owner | Rationale |
| --- | --- | --- | --- | --- |
| N1 | Live hint to a device on another replica or site | Frame received p95 ≤ 1 s, p99 ≤ 3 s after the editor's acknowledgement. A frame received before that acknowledgement counts as delivered at 0 s. ≥ 99.9 % received in a fault-free window. | Pending | One `NOTIFY` hop and a local socket write. Best effort, so a ratio is stated. |
| N2 | Gap recovery, socket stayed connected | Every replica resubscribed ≤ 30 s and every connected device holds R ≤ 60 s after the transport is usable again | Pending | Detect gap, resubscribe, send a refresh hint. No replay assumed. |
| N3 | Device whose socket dropped | Device holds R ≤ 420 s after the later of its socket loss and the row's WS restore | Pending · C4 | 30 s detection + 300 s assumed client delay + 60 s sync + 30 s margin. |
| N4 | Pending device approval | First status poll after the approver's acknowledgement returns approved on any admitted replica. Socket delivery per N1. After a gap the requester obtains it ≤ 60 s. | Pending | Status polling is an authoritative Read, independent of the bus. |
| N5 | Duplicate and stray effects | Per committed eligible change: at most 1 push submission, sent by the origin. 0 frames to the acting device. 0 frames or pushes for a rolled-back change. | Pending | FND-01 Push and WS contracts. |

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
| Single cipher edit (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9 |
| Password login token (Write) | 300 / 800 | 400 / 1 000 | 400 / 1 000 | 1 000 / 1 600 | Pending · C9 |
| Token refresh (Write) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9 |
| Import, 1 000 items (Write) | 5 000 / 10 000 | 5 100 / 10 100 | 5 100 / 10 100 | 5 200 / 10 200, writer-local or batched only | Pending · C9 |
| Reserve, download grant (Reserve, Grant) | 150 / 400 | 250 / 600 | 250 / 600 | 650 / 1 000 | Pending · C9 |
| Upload, F-small (Upload) | 500 / 1 500 | 700 / 1 800 | 700 / 1 800 | 1 100 / 2 200 | Pending · C6, C9 |
| Upload, F-large (Upload) | 2 000 / 5 000 | 3 000 / 6 000 | 3 000 / 6 000 | 3 400 / 6 400 | Pending · C6, C9 |
| Download first byte, application-served (Bytes) | 200 / 500 | 200 / 500 | 200 / 500 | 300 / 600 | Pending |

- **P0:** no absolute budget. Each class stays within 1.10 × p95 and 1.15 × p99 of the pinned baseline on the same hardware and data.
- **Strict rule:** P2 and the P3 writer site add one 40 ms round trip per commit.
- **P3 remote column** is the writer-site budget plus 40 ms per sequential SQL round trip. Sync: 840 ms for S-personal (21), 1 000 ms for S-org (25), 920 ms for S-large (23). Assumed ceilings elsewhere: light read 3, application-served download 2, edit, refresh, reserve, grant and upload 10, login 15. If DB-01 counts more, the budget or the query path changes before qualification.
- **P3 remote import** executes one insert per item inside the transaction (`src/api/core/ciphers.rs:941-968`, `src/db/models/cipher.rs:579-581`). Revision updates are deferred and written once after commit (`src/db/mod.rs:363-394`). 1 000 inserts at 40 ms is a 40 s floor, so that path is not qualified. Batching, or running imports next to the writer, is a prerequisite for the remote column.
- **Presigned downloads** go straight to storage and are measured there by FIL-05, not at ingress.
- **Peak and surge:** budgets × 1.5. **After a loss:** budgets hold again within 5 min of the row's API deadline, for columns that are S in its FND-01 cell.
- If P3 remote execution misses its column, qualify ingress-only forwarding against the P2 column plus 40 ms and keep REL-03 open.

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
| Node restore < client detection | 10 < 30 | A reconnecting client finds an admitted survivor. |
| Gap recovery ≥ resubscribe | 60 ≥ 30 | Hints can only follow resubscription. |
| Socket-drop convergence ≥ its parts | 420 ≥ 30 + 300 + 60 | Detection, client delay, sync. |
| Policy age ≥ 2 pulls | 120 ≥ 2 × 30 | One lost pull never fences a healthy replica. |
| Isolation withdrawal ≤ policy age | 30 ≤ 120 | Authority loss fences first. Policy age is the backstop, and A7 covers short outages. |
| Forced failover ≥ its steps | 900 ≥ 30 + 60 + 300 | Leaves about 8 min for the recovery-point check and the durability declaration. |
| Strict rule in commit budgets | P2 − P1 ≥ 40 for every single-commit class, including import | One inter-site round trip per commit. |
| Remote column ≥ writer-site budget + round trips | 1 250 − 400 ≥ 840, 1 450 − 450 ≥ 1 000, 2 500 − 1 500 ≥ 920, and the same at p99 | 21, 25 and 23 round trips at 40 ms. Other classes use their stated ceilings. |
| Forced-failover takeover | 16 min = 15 min + 60 s, 31 min = 30 min + 60 s | Workers become eligible with API restore, then poll and margin. |
| Two-site strict rule after a site loss | Mutations X until declared | One site cannot satisfy a two-site rule. RPO stays 0 for what was acknowledged. |

## Contestable targets

| ID | Proposed default | Alternative | Cost of the alternative |
| --- | --- | --- | --- |
| C1 | Strict remote acknowledgement, SQL RPO 0 in P2 and P3 | Asynchronous remote copy | Up to 30 s of acknowledged writes lost on site failure, including revocations. Gains about 40 ms per write. |
| C2 | Operator-driven forced failover: 15 min (P2), 30 min (P3 authority lost) | Automatic cross-site promotion in ≤ 2 min | Needs third-site quorum and automated fencing of sessions and file credentials. A wrong election risks two histories. |
| C3 | 15 s authority check lapse, 30 s withdrawal, 120 s policy age | 5 s, 10 s and 60 s | Faster withdrawal. More false fences and socket drops on WAN jitter. |
| C4 | Socket-drop convergence ≤ 420 s | ≤ 120 s | Needs a client reconnect delay of at most 30 s (30 + 30 + 60). Client changes are out of scope. |
| C5 | Lease 60 s, attempts at 20 and 40 s, stop at 50 s, takeover 120 s | Lease 15 s, attempts at 4 and 8 s, stop at 12 s, poll 15 s, takeover 45 s | Four times the renewal writes. Every brief stall above 12 s stops a worker. |
| C6 | File RPO 0: upload acknowledged only when durable in every required copy | Asynchronous object copy | Up to 15 min of completed uploads lost on site failure. Gains upload latency and a wider choice of storage products. |
| C7 | Backup rebuild: SQL ≤ 5 min, files ≤ 1 h, restore ≤ 4 h | 1 min, 5 min and 1 h | Continuous object backup and a warm restore environment. |
| C8 | 1 000 users, about 400 000 ciphers, 50 req/s | 10 000 users, 500 req/s | Larger lab, connection budget and re-derived sync budgets. Claims cover only the tested size. |
| C9 | P3 remote site budgets are additive: sync 1 250 / 1 850 ms, edits 650 / 1 000 ms, import writer-local or batched | Parity with P2 (400 / 1 000 ms) | Unreachable at 40 ms without reducing sync to about one round trip. Otherwise ingress-only forwarding, and REL-03 stays open. |
| C10 | After losing one of two data-bearing sites, an operator may declare single-site durability within 15 min, with a recorded recovery point and review within 24 h | Mutations stay X until the second site's copy is back | No window without a cross-site copy. Write outage lasts as long as the site repair, possibly days. |

## Decisions for other packages

This page resolves the FND-01 open decision assigned to FND-02.

| Package | What it takes from here |
| --- | --- |
| DB-01 | Pin the sequential round-trip count for every qualified cohort and class. The P3 remote budgets assume 21, 25 and 23, and the stated ceilings for other classes. |
| DB-06, NET-05 | Import needs batching or writer-local execution before the P3 remote column can be qualified. |
| DB-07 | Writer restore 60 s (120 s in P3). Fast failure split 2 s + 2 s + reply within 5 s, including in-flight requests. Ambiguous outcomes listed, never replayed. |
| FIL-05 | Required object copies per profile, completed-upload definition, expected state at the recovery point, 15 min asynchronous window, old signed URLs and presigned download latency |
| LAB-02, DB-07, FIL-05, OBS-01 | Prove the clock-error allowance and the fence across open SQL sessions, uploads in flight and running workers. Retain the old writer's evidence so that a commit absent from the promoted history is observable. |
| OBS-01 | The [measurement definitions](#measurement-definitions) are the objectives to map. Thresholds: lag 5 s, authority check lapse 15 s, withdrawal 30 s, policy age 120 s, lease 60 s. |
| BUS-05, CFG-08 | N1 to N5, counted at the client. Convergence within 60 s without hints or replay. |
| JOB-04 to JOB-06 | J0 to J5. Claims void after an authority change. Stop rule for external submissions. Worker eligibility follows API restore. |
| AVL-03 to AVL-05 | Zero-escape rule, withdrawal deadlines, 5 s retryable errors, A1, A4, A7. Any stale-tolerant class needs owner approval. |
| CFG-09 | A3: drain before activation, zero admissions under superseded restrictions |
| NET-01 | Verify dead-server detection and reconnect timing for each supported client. N3 and C4 change if they differ. |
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
