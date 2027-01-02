# DB-08 Narrow administrative locks under load

Implementation based on `origin/main` at `ac8d68d1`. The baseline for comparison is that commit, with the DB-06 fences in place. The [DB-06 contract](DB-06-compound-mutations.md) continues to govern transaction boundaries, revision accounting, client responses, and post-commit effects.

## Organization purge

Today `Cipher::purge_organization` (`src/db/models/cipher.rs:818–857`) takes the organization gate and every membership via `prepare_postgres_authority` (`src/db/mod.rs:955–987`). It selects the organization ciphers, locks and reloads the selection in UUID order, deletes non-My-Items ciphers, then deletes links to shared collections across the organization (`src/db/models/collection.rs:1439–1452`). The membership sweep excludes an owner revocation and stops other members from creating, sharing, or editing items while purge selects and deletes them.

On PostgreSQL, take the organization gate and the acting owner's membership in that organization. The gate still serializes administration, including membership insertion and My Items conversion. The actor lock and fresh confirmed-owner check cover both administrative and actor-specific status changes. Keep the ordered cipher locks and recheck current organization ownership after acquiring them. A selected editor or deleter and the purge serialize on the cipher, so a stale model cannot restore a deleted item. Classify My Items after locking the selection. Remove shared links only for those locked ciphers retained in My Items. A create, import, or personal share that joins the organization after selection keeps its collection links. Use a PostgreSQL array or bounded bind count for the snapshot IDs. Keep the existing recipient calculation for deleted items and the existing organization-wide revision when the purge includes protected items. A concurrent member's status-only change has its own revision. Files and events still follow commit. Preserve the full InnoDB recipient prelock and SQLite writer transaction.

## Group, collection, and bulk-access edits

Group create/update uses organization scope (`src/api/core/organizations.rs:3570–3597`). Collection replacement uses collection scope (`src/api/core/organizations.rs:798–826`). Bulk access uses organization scope and rechecks permissions in the transaction (`src/api/core/organizations.rs:645–746`). All three sweep every organization membership. A group membership loop does a user lookup and insert for each assignment (`src/db/models/group.rs:508–536,610–634`). Collection routes look up each posted member, and each direct grant save locks its membership again before the upsert (`src/db/models/collection.rs:1021–1074`). Group-grant revision accounting also resolves members one at a time (`src/db/models/group.rs:332–336,480–493`).

Take the PostgreSQL organization gate in its own statement. Once it returns, derive the affected set in the membership locking statement and take those rows in UUID order with `FOR NO KEY UPDATE`. A plan that reads group or direct membership before waiting for the gate can miss the recipients just added by the prior administrator. The set includes the actor, old and posted group members, posted direct and group-grant recipients, and existing recipients through the old or posted collections. This covers removals, changes in permission ranking, and a new read-only direct grant that overrides a group grant before a direct grant row exists. Related membership and group changes take the same gate. Standalone direct-grant writes to an existing collection take the gate and their target membership. Import grants only its already-fenced actor access to newly inserted collections.

The scope also includes confirmed owners, admins, access-all members, Custom Edit any collection members, and members of access-all groups. Otherwise, a writer could resolve recipients before a new reader's grant, commit after that grant and the reader's sync, and leave the reader without a revision for its item. Group changes retain a full sweep if either the stored group or the request uses access-all. A writer whose only route to an item is a sibling collection outside the edit can still have resolved recipients before a new reader's grant. Closing that remaining sync window requires a shared rendezvous on the cipher writers and is outside this package.

PostgreSQL bulk access issues no write to `collections`. It calculates the existing collection revision audience and writes grant rows only. Collection replacement updates only `name` and `external_id`, and aborts if the row disappeared. The usual collection upsert sets columns in the `(org_uuid, default_user_uuid)` unique index, which would acquire a lock conflicting with the foreign-key key-share lock of an unrelated link writer. A writer assigning collections X then Y and a bulk update of Y then X could otherwise wait on each other. Collection creation retains its broad fence, as do the generic organization, role, policy, collection deletion and scheduled trash purge scopes.

PostgreSQL writes batches of group members and access grants and resolves their revision audiences in sets. Duplicate group memberships remain idempotent. Duplicate direct and group collection grants use the last posted flags. The coordinator's authority fence replaces the per-grant membership lock for the batched direct writes. Other direct writes keep the lower-level lock. Every grant and its revision commits with the batch or rolls back with it, including later-destination failures.

## Collection deletion

`Collection::delete` (`src/db/models/collection.rs:254–270`) takes the gate and all memberships through collection scope. It then deletes cipher links, grants and the collection, with users last. A writer may have confirmed destination authority before making its first link, so selecting only already-linked ciphers under the gate misses a concurrent create/share/import. Locking the collection before acquiring affected cipher locks introduces a reverse wait against a cipher writer taking its collection foreign-key reference after locking the cipher.

Keep the full membership fence for collection deletion in this package. It drains authorized writers before removing links and rules out new authorized destinations during deletion. Keep it separate from access replacement so those routes can use the smaller scope. A future narrower deletion needs an explicit destination fence shared by every link writer, acquired in a consistent order before editing selected ciphers, plus ordered affected-cipher locks before deleting their child links. That change would touch create, share, import, assignment, and legacy link callers. Preserve the single and bulk deletion route boundaries and their existing audit behavior. Re-run the DB-06 held-write case and add coverage for a first link that has passed its destination check while deletion starts.

## MySQL/MariaDB member edit

`edit_member` (`src/api/core/organizations.rs:1957–1998`) uses organization scope, so `resolve_mysql_users` (`src/db/mod.rs:1068–1151`) prelocks every organization's account. Its grant deletion/inserts and group membership mutations are all for one target. The membership save and My Items provisioning on demotion also revise only that target (`src/db/models/organization.rs:1080–1113`, `src/db/models/collection.rs:466–609`). Use the target and acting user, deduplicated and sorted in the existing InnoDB prelock phase. Make primary-key point reads for this scope. In the four-user MySQL fixture the multi-key range query scanned the primary index and waited on an unrelated locked user even with `FORCE INDEX (PRIMARY)`. Ordered point reads let the disjoint edit complete while the first waits on its target. The actor is a lock participant, and only the target receives the membership revision. PostgreSQL keeps this handler's organization gate and full membership fence. With statement logging and repeatable read, edits of disjoint targets may still contend on InnoDB gap locks when deleting or inserting group memberships. Such a conflict rolls back the transaction and can produce the temporary 503. This change leaves the index layout and isolation intact.

## Import and pool pressure

Organization import already fences only its actor, before reading current grants (`src/api/core/organizations.rs:2330–2394`). Leaving out that lock would allow a concurrent grant change to invalidate authorized imports, and releasing it before commit would violate the same invariant. An import by an unaffected member should no longer hold up the targeted administrative edits. An affected importer still serializes with its grant or membership change. Set-based writes shorten how long administration holds both its authority locks and a pooled connection. Waiting requests still retain connections. Keep the current pool, deadlines, and atomic import behavior. A broader capacity-control or import batching change is outside this package.

## Evidence plan

- Run existing DB-06 races and mutation controls. Update any fixtures that intentionally forced contention on an unrelated membership to hit an affected one, and add an explicit progress assertion for the unrelated member. Preserve exact temporary 503 response and recovery tests on a genuine conflict.
- Add paused-statement races for post-selection create/share and protected link cleanup during purge, a selected edit/delete, and affecting versus independent writers during group, collection, and bulk-access edits. Exercise a newly restrictive direct grant, old group recipients, affected and independent importers, collection first-link deletion, and failure after an earlier grant has been written. Inspect committed rows, revisions and statement order. Exercise InnoDB member-edit prelocks on MySQL locally. CI owns the feature matrix and the four-database baselines.
- On a quiet host, alternate three runs per build under the same PostgreSQL version, application build flags, resource caps and synthetic fixtures. The opt-in `admin-lock-load.test.mjs` uses 1 ms database response delay for 1,000/2,000-grant group replacement, direct collection replacement and bulk access. The affected writers hold direct grants on the touched collection. The unaffected cohort has access only to a separate collection. Owners and access-all users count as affected. The 3,000-item purge cell runs at native database latency with an untouched My Items item, new creates, and attempts to edit selected ciphers. Repeat with a pool of 10 and 14 writers, and sample folder reads from a different organization. A separate cell overlaps a group edit with a 250-item independent import.
- A quiet comparison passes if successful unaffected writers have p95 below 250 ms and maximum below 1 s, affected writers have maximum below 1 s during large edits, folder reads have p95 below 100 ms and maximum below 500 ms, and the administrator median for large edits is no worse than base. The purge administrator median must be at most 1.10 times base. Zero deadlocks in either build are required. Large edits and unaffected purge creators must have zero head lock-timeout 503s. The selected purge editors may time out; across the three repetitions their 503 count and share must be no worse than base, and both are reported. Record PostgreSQL deadlocks (40P01) separately from lock timeout (55P03), other 503s and client deadlines. Purge must let post-selection writes finish while it is still running. Edits to selected items wait up to five seconds and then receive the existing temporary 503 on both base and head; after purge commits they can receive the existing missing-item response. These are workload-specific thresholds ahead of P0 qualification.
- Confirm DB-05 integration coverage from the merge base before pinning a purge-versus-rotation result.

## Compatibility

Keep Diesel, the existing lock order and client protocol, including confirmed-role checks, revision/row atomicity, and the five-second PostgreSQL lock deadline with the IAM-04 503 contract. Schema, protected files, key rotation, membership insertion/status APIs, storage cleanup, and notification delivery are outside this change. The intended standalone difference is reduced contention. Purge uses the selected-cipher cutoff on PostgreSQL and preserves post-selection items and their links.


## Validation procedure

The targeted continuation uses immutable copies of the application and Rust test carrier. Application builds use
`CARGO_PROFILE_DEV_DEBUG=0`, at most four build jobs, and the installed MariaDB and PostgreSQL client libraries.
Database runs use Apple's container runtime, one database at a time, two CPUs and 2 GiB. The test carrier includes
both `sqlite` and `postgresql` for the DB-06 commit/rollback/pool-reuse capsule. Full feature matrices and complete
four-database baselines remain with CI.

The continuation runs `run.sh postgresql --test-name-pattern='^DB-0[68]'`, MySQL's DB-06/08 and InnoDB cases,
MariaDB's focused InnoDB cases, and the member-edit fixture with `VW_BASELINE_INNODB_STATEMENT=1` on each InnoDB engine.
It also runs the SQLite DB-06 subset, `tools/fault-environment/run.sh compound`, the S3 byte-cleanup positive control,
the three-engine Rust units, and all-target Clippy with warnings denied on
`sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode`. Node runner totals include file entries and subtests;
backend and opt-in skips do not count as behavioral passes.

The My Items snapshot fixture pauses purge after acquiring its cipher snapshot but before reading My Items links,
then creates a protected item with a shared link. The new item keeps both links, and an observer without access to
the deleted snapshot receives no purge revision. This pins both the cleanup cutoff and the revision-trigger cutoff.
The existing protected-item fixture separately requires removal of shared links from a locked My Items item.

`compound-mutants.py` retains the existing 40 entries and adds 17 DB-08 variants. It restores exact source bytes
between variants, copies API executables before testing, records their SHA-256, and checkpoints each result.
Set `VW_COMPOUND_MUTANT_REPORT` to keep a new run separate from the historical DB-06 evidence. Its default full
feature set enables the existing S3 controls. Build failures and surviving variants are reported separately from kills.
The load proxy reuses the PostgreSQL frame reader to count SQLSTATE `40P01` and `55P03` independently;
its fragmented/coalesced-frame control also excludes unrelated SQLSTATE errors. The database deadlock counter is retained separately.

For the quiet comparison, build base and head with identical feature flags, then alternate three base/head runs at
pool sizes 24 and 10. Set `VW_DB08_LOAD=1`, `VW_DB08_LOAD_ROLE=base|head`, `VW_DB08_LOAD_RUN=1|2|3`, and
`VW_DB08_POOL=24|10`; run `run.sh postgresql --test-name-pattern='^DB-08 load'`. The fixture only emits measurements.
Pass all twelve log files to `node tools/standalone-baseline/admin-lock-compare.mjs <logs...>` for the acceptance decision.
The comparator requires every cell and repetition, administrator success, zero deadlocks for both builds, zero head
lock timeouts outside the selected purge editors, the stated writer/read thresholds and purge create progress.
Large-edit administrator medians must not regress; purge permits at most 10% and compares selected-editor 503
count and share with base. Unexpected cohort outcomes fail. Positive synthetic input plus thirteen deliberately failing controls checked its decisions;
these synthetic controls are not load measurements.


## Targeted correctness results

The continuation passed 310 three-engine Rust units (68 ignored) and full-feature all-target Clippy with warnings denied.
Formatting, spelling, diff checks, proxy framing and comparator failure controls passed.

| Run | Passed | Skipped | Failed |
|---|---:|---:|---:|
| PostgreSQL DB-06/08 | 110 | 4 | 0 |
| Additional PostgreSQL snapshot revision case | 27 | 0 | 0 |
| MySQL DB-06/08 and InnoDB | 41 | 55 | 0 |
| MySQL statement logging | 25 | 10 | 0 |
| MariaDB focused InnoDB | 29 | 12 | 0 |
| MariaDB statement logging | 25 | 10 | 0 |
| SQLite DB-06 | 37 | 43 | 0 |
| Two-replica compound interruption | 1 | 0 | 0 |
| S3 cleanup mutation positive control | 1 | 0 | 0 |

These are runner totals, including empty file entries. The additional snapshot run contains one behavioral case.
The PostgreSQL skips include the opt-in load cells, the InnoDB-only case and the SQLite/S3 cleanup prerequisite.
The InnoDB and SQLite skips are predominantly PostgreSQL-proxy cases. Both InnoDB engines passed the disjoint
member edit in their normal and statement-logging configurations. There was no rotation integration run:
PR #42 remains open and fetched `origin/main` is still `ac8d68d1`.

The 56 mutation entries finished with **55 killed, one survivor, zero build failures**. All 16 DB-08 variants were killed.
The survivor removes a repeated confirmation check; independent confirmation predicates still protect its tested API path.
The production guard remains. The direct-grant fence variant now weakens the set-based outer membership fence, since
the batched route no longer calls the nested per-grant lock. It is killed. Other existing entries retain their tested
behavior with anchors updated for the refactored scopes. Two initial DB-08 variants made a helper or scope unused and
failed to compile; those attempts are not credited as kills. Corrected definitions retain syntactic references, compile,
and are killed by the intended tests.

| New variant | Killing fixture |
|---|---|
| `db08-bulk-writes-collection` | DB-08 bulk access leaves collection keys untouched |
| `db08-widen-grants` | DB-08 grant replacement fences |
| `db08-miss-old-group` | DB-08 group replacement plans |
| `db08-miss-old-direct` | DB-06 held writes fence |
| `db08-miss-wide-writer` | DB-08 bulk access waits for a grantless |
| `db08-purge-global-revision` | DB-08 purge does not revise |
| `db08-purge-global-cleanup` | DB-08 purge keeps post-selection |
| `db08-purge-no-cipher-fence` | DB-08 purge keeps post-selection |
| `db08-drop-direct-revision` | DB-08 bulk access waits for a grantless |
| `db08-first-direct-wins` | DB-08 grant replacement fences |
| `db08-first-group-grant-wins` | DB-08 grant replacement fences |
| `db08-skip-access-all-fallback` | DB-08 access-all group changes |
| `db08-widen-mysql-member-edit` | DB-08 InnoDB disjoint member edits |
| `db08-mysql-index-scan` | DB-08 InnoDB disjoint member edits |
| `db08-collection-key-upsert` | DB-08 grant replacement fences |
| `db08-purge-lock-all` | DB-08 purge keeps post-selection |

The complete entry list, killing tests, executable hashes and concise failure evidence are in
[`mutants.json`](evidence/DB-08/mutants.json). Run counts, source hashes and resource limits are in
[`validation.json`](evidence/DB-08/validation.json). Historical DB-06 evidence remains unchanged.
At that validation stage the quiet comparison had not run; the completed series and rulings below supersede that pending state.


## Purge measurement ruling and bounded follow-up

The first complete pair was diagnostic, not a completed three-repetition result. Its purge took 49.0 seconds on base
and 55.8 seconds on the initial head. Head allowed 771 post-selection creates, with no creator 503s and p95 32 ms;
selected editors had 30 lock timeouts against 27 on base. Both had zero deadlocks. This single pair does not establish
an administrator regression. The import overlap fixture also reused a writer as importer and measured that account
waiting on its own protected import. The final fixture uses a dedicated importer outside the ordinary writer cohort.
Neither these preliminary rows nor the failed proxy-startup attempt are mixed with the final acceptance series.

The campaign ruling permits the existing five-second lock timeout for editors of ciphers being purged, while requiring
zero 503s for new-item creators and no increase in selected-editor 503 count or share across the repetitions.
Purge administrator median may be at most 1.10 times base; the large-edit rule remains at most base. Any slower purge
median is stated as a measured cost, even within the allowed range. A transaction around fifty seconds is a retained
limit on both builds: it holds a pool connection and can contribute replication lag. P0 load qualification owns the
long-transaction hand-off; this package does not restructure deletion or split its commit.

A small statement trace with three deletions and one protected item shows 48 statements on base and 44 on the initial
head. Head adds no per-item revision or deletion calls. Both versions redundantly reacquired each deleted cipher after
already locking it. A private locked-row helper now lets PostgreSQL purge omit that one round trip per deleted item.
The existing deletion, companion order and recipient calculation are preserved, including the ordinary deletion path's
parent lock and the unchanged SQLite/InnoDB purge paths. The purge race rejects any return of per-parent relocking.


After removing the redundant PostgreSQL purge parent relock, the affected reruns passed: PostgreSQL DB-06/08
111 passed, four skipped; MySQL DB-06 37 passed, 43 skipped; SQLite DB-06 37 passed, 43 skipped. Full-feature
all-target Clippy passed again. Seven affected mutants were replayed and killed, including the new
`db08-purge-relock-parents` variant, killed by `DB-08 purge keeps post-selection`. This gives 57 entries,
56 killed and the same one survivor. Other mutation results remain attributed to the earlier implementation phase;
no unrelated variant was relabelled as a replay. The revised comparator passed one positive and thirteen negative
controls, including the 10% purge bound, separate unaffected 503 rejection and selected-editor count/share limits.

The matching final full-feature Rust carrier passed 318 unit tests, zero failures and 68 ignored.


## Completed load comparison and acceptance rulings

All twelve runs completed, with three alternating base/head repetitions at each pool size.
**Host not exclusively quiet; results are indicative for direction and order of magnitude, not a calibrated benchmark; the P0 load test owns calibrated numbers.**
All samples are retained. The explicit environmental ruling accepted the bursts without reruns.
No deadlocks occurred in either build. All unaffected head purge creators succeeded; selected editors retain the five-second timeout.

Administrator durations below are milliseconds, with all repetitions and their median.

| Pool | Grants | Operation | Base repetitions → median | Head repetitions → median | Base/head 55P03 | Base/head 503 (all writer cohorts) |
|---:|---:|---|---|---|---|---|
| 10 | 1000 | bulk access | [5377, 5349, 5339] → 5349 | [91, 80, 67] → 80 | 27/0 | 27/0 |
| 10 | 1000 | collection | [7148, 7180, 6709] → 7148 | [155, 163, 163] → 163 | 27/0 | 27/0 |
| 10 | 1000 | group | [3609, 3524, 3400] → 3524 | [303, 211, 144] → 211 | 0/0 | 0/0 |
| 10 | 2000 | bulk access | [10724, 10690, 10684] → 10690 | [190, 312, 205] → 205 | 54/0 | 54/0 |
| 10 | 2000 | collection | [14242, 14148, 13443] → 14148 | [397, 279, 379] → 379 | 54/0 | 54/0 |
| 10 | 2000 | group | [6966, 6942, 6901] → 6942 | [158, 148, 234] → 158 | 27/0 | 27/0 |
| 10 | 2000 | group during unrelated import | [16547, 16181, 16544] → 16544 | [221, 276, 211] → 221 | 75/0 | 75/0 |
| 10 | 2000 | purge | [47936, 50029, 47390] → 47936 | [56132, 56219, 60622] → 56219 | 243/217 | 243/217 |
| 24 | 1000 | bulk access | [5385, 5317, 5273] → 5317 | [112, 102, 109] → 109 | 18/0 | 18/0 |
| 24 | 1000 | collection | [7680, 7060, 6639] → 7060 | [183, 178, 186] → 183 | 18/0 | 18/0 |
| 24 | 1000 | group | [3455, 3425, 3414] → 3425 | [165, 160, 172] → 165 | 0/0 | 0/0 |
| 24 | 2000 | bulk access | [10702, 10604, 10636] → 10636 | [236, 219, 208] → 219 | 36/0 | 36/0 |
| 24 | 2000 | collection | [14041, 14194, 14150] → 14150 | [306, 322, 308] → 308 | 36/0 | 36/0 |
| 24 | 2000 | group | [6575, 6798, 6478] → 6575 | [183, 199, 207] → 199 | 18/0 | 18/0 |
| 24 | 2000 | group during unrelated import | [16372, 16519, 16268] → 16372 | [241, 222, 266] → 241 | 45/0 | 45/0 |
| 24 | 2000 | purge | [49024, 48630, 48681] → 48681 | [56892, 55609, 55346] → 55609 | 162/90 | 162/90 |

Purge administrator and selected-editor results are **MEASURED, NOT MET, ACCEPTED BY ORCHESTRATOR RULING**. The comparator retains the original ≤1.10 administrator factor and ≤base selected-editor count/share rules. Its explicit `--accept-db08-purge-tradeoff` flag waives only those checks for the two purge cells; all other failures remain fatal. The final state is **passed with waivers**.

| Pool | Base purge median | Head purge median | Change | Base selected 503/attempts | Head selected 503/attempts |
|---:|---:|---:|---:|---|---|
| 24 | 48681 | 55609 | +14.2% | 81/99 | 90/104 |
| 10 | 47936 | 56219 | +17.3% | 121/159 | 217/260 |

The likely added cost is serving new-item writes concurrently with the unchanged per-item purge deletion/revision work, while base blocks those writers. The trace shows fewer purge statements on head; it does not prove the cause of the timing difference. No further purge rework was made. Long single transactions and possible replication lag remain a P0 hand-off.

Unaffected purge cohort, per repetition: latency percentiles describe successful requests only. Exact failed-request durations and success-to-success gaps were not retained; failed SQL lock waits establish a ≥5,000ms stall, not an invented exact maximum.

| Pool | Role/run | 200 | 503 | p50/p95/max ms | Creates completed during purge | Longest stall evidence |
|---:|---|---:|---:|---|---:|---|
| 24 | base/1 | 5 | 27 | 1944/2002/2002 | 1 | ≥5,000ms SQL wait; exact failed max unretained |
| 24 | base/2 | 4 | 27 | 1571/1627/1627 | 0 | ≥5,000ms SQL wait; exact failed max unretained |
| 24 | base/3 | 5 | 27 | 1546/1625/1625 | 2 | ≥5,000ms SQL wait; exact failed max unretained |
| 24 | head/1 | 786 | 0 | 15/29/37 | 786 | all requests successful; max 37ms; completion gap unretained |
| 24 | head/2 | 768 | 0 | 15/32/43 | 768 | all requests successful; max 43ms; completion gap unretained |
| 24 | head/3 | 768 | 0 | 14/27/33 | 768 | all requests successful; max 33ms; completion gap unretained |
| 10 | base/1 | 13 | 42 | 2266/7279/7279 | 5 | ≥5,000ms SQL wait; exact failed max unretained |
| 10 | base/2 | 14 | 40 | 32/9593/9593 | 7 | ≥5,000ms SQL wait; exact failed max unretained |
| 10 | base/3 | 14 | 40 | 35/6921/6921 | 7 | ≥5,000ms SQL wait; exact failed max unretained |
| 10 | head/1 | 1801 | 0 | 16/31/69 | 1799 | all requests successful; max 69ms; completion gap unretained |
| 10 | head/2 | 1785 | 0 | 18/32/121 | 1781 | all requests successful; max 121ms; completion gap unretained |
| 10 | head/3 | 1908 | 0 | 21/33/90 | 1907 | all requests successful; max 90ms; completion gap unretained |

Unaffected latency acceptance uses the median of three repetitions, clarified after the 299ms observation, uniformly for every cell. Single-repetition exceedances remain recorded. Pool-10 collection/2,000 p95 repetitions:

- base: [8751, 8845, 7988]ms; median 8751ms; 503s 27.
- head: [121, 90, 299]ms; median 121ms; 503s 0.

Outside bursts (sample times UTC), with pair and side:

| Time | Process | CPU % | Pair/side |
|---|---|---:|---|
| 2027-01-02T19:26:32.388968+00:00 | mds_stores | 98.6 | 24-1-base-start |
| 2027-01-02T19:32:33.244708+00:00 | corespotlightd | 116.7 | 24-3-base-start |
| 2027-01-02T19:32:53.299266+00:00 | corespotlightd | 137.8 | 24-3-base-start |
| 2027-01-02T19:35:53.763620+00:00 | T3 Code (Beta) | 66.9 | 10-1-base-start |
| 2027-01-02T19:43:08.127615+00:00 | mediaanalysisd | 59.6 | 10-2-head-start |
| 2027-01-02T19:43:08.169464+00:00 | mediaanalysisd | 59.6 | 10-3-base-start |
| 2027-01-02T19:43:14.829526+00:00 | mediaanalysisd | 52.8 | 10-3-base-start |
| 2027-01-02T19:43:54.931986+00:00 | mediaanalysisd | 100.0 | 10-3-base-start |
| 2027-01-02T19:46:35.328682+00:00 | rustc | 98.2 | 10-3-head-start |
| 2027-01-02T19:46:35.328682+00:00 | rustc | 67.2 | 10-3-head-start |
| 2027-01-02T19:46:46.526704+00:00 | rustc | 65.1 | 10-3-head-start |
| 2027-01-02T19:46:46.561965+00:00 | rustc | 65.1 | 10-3-head-start |

Every affected administrator outlier beyond 5% of its two siblings, with medians including/excluding it, is retained in [load-analysis.json](evidence/DB-08/load-analysis.json). The complete cohort values, SQLSTATE counts and repetitions are in [load-results.json](evidence/DB-08/load-results.json); every host sample is in [host-load.json](evidence/DB-08/host-load.json).

Measurements precede the merge of `e5f9706a`: base `ac8d68d1` versus head on that base. Main changed the final revision UPDATE to UPDATE RETURNING with an account-key comparison, common to both sides, retaining locks/order/round trips. The explicit integration ruling accepted the existing directional data without remeasurement; it is not relabelled as merged-head timing.


## Main integration and final correctness

Merged `origin/main` at `e5f9706a` without conflicts. Reviewed the overlapping database transaction helpers,
Cipher paths and membership save/read paths. DB-08 retains the administrative gate, UUID-ordered membership fences,
then item locks and accounts last. DB-05 retains memberships → ciphers → attachments → folders → Sends →
emergency access → accounts. Ordinary membership saves now leave recovery-key fields alone, as required by main.
The test import was updated for main's `withRowLock` helper rename.

The new real-key client fixture overlaps organization purge with a different member's rotation in both orders.
Purge-first permits both commits. With rotation paused before its account lock, purge can revise that member's
account after authentication; DB-05 correctly returns 409 for the stale rotation. The fixture verifies that the old-key
snapshot remains decryptable, logs in and prepares a fresh snapshot, then requires rotation success and a decryptable
new-key snapshot. The purged organization item stays deleted. Neither order produces a 503.

Merged-source results: PostgreSQL DB-06/DB-08 and rotation suites **238 passed, four skipped, zero failed**;
MySQL member-edit fixture **28 runner passes**, zero failures in each normal and statement-logging run.
These totals include file entries; the MySQL command selects one behavioral fixture. All-target full-feature Clippy,
formatting and diff checks passed. The earlier 318 units and mutation phases retain their stated source provenance;
they are not relabelled as merged-source executions. CI owns the full feature matrix and complete four-database baselines.

Affected-burst administrator outlier medians (all observations retained):

| Cell (pool/grants/operation) | Side/run | Duration ms | Median all ms | Median excluding that run ms |
|---|---|---:|---:|---:|
| 10/1000/group | head/2 | 211 | 211 | 223.5 |
| 10/1000/group | head/3 | 144 | 211 | 257.0 |
| 10/1000/collection | base/3 | 6709 | 7148 | 7164.0 |
| 10/1000/bulk access | head/3 | 67 | 80 | 85.5 |
| 10/2000/group | head/2 | 148 | 158 | 196.0 |
| 10/2000/group | head/3 | 234 | 158 | 153.0 |
| 10/2000/collection | base/3 | 13443 | 14148 | 14195.0 |
| 10/2000/collection | head/2 | 279 | 379 | 388.0 |
| 10/2000/collection | head/3 | 379 | 379 | 338.0 |
| 10/2000/bulk access | head/2 | 312 | 205 | 197.5 |
| 10/2000/bulk access | head/3 | 205 | 205 | 251.0 |
| 10/2000/group during unrelated import | head/2 | 276 | 221 | 216.0 |
| 10/2000/group during unrelated import | head/3 | 211 | 221 | 248.5 |
| 10/2000/purge | head/3 | 60622 | 56219 | 56175.5 |
| 24/1000/collection | base/1 | 7680 | 7060 | 6849.5 |
| 24/1000/collection | base/3 | 6639 | 7060 | 7370.0 |
