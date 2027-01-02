# DB-06 Protect compound vault mutations

DB-06 extends DB-04's `DbConn::transaction` and `RevisionScope`. SQL companions and revisions commit together;
external events, notifications and object operations on the converted vault paths follow the outer commit.
No schema or dependency changes.
The key rotation handler is unchanged and remains owned by DB-05.

## Inventory and boundaries

The inventory starts at DB-04 on `origin/main`, before this package.

| Operation | DB-04 boundary | DB-06 boundary and contention checks |
|---|---|---|
| Personal cipher create | One transaction for cipher, attachment metadata, folder, favorite, archive and revisions | Retained; folder validation and ownership checks run inside it. A failed companion rolls back the cipher. |
| Cipher update, including attachment keys/names, folder and favorite | Writes atomic; existence, access and stale-revision checks outside the transaction | Lock and reload the cipher, protect its authorization rows, then validate and write in the same transaction. A missing cipher or full content edit of a trashed cipher is rejected after access checks. |
| Create/share/move to organization | Each item atomic, including its collection links | Existing items are locked and reloaded; destination membership, collection and grant rows are protected through commit. Quota rejection rolls back sharing. |
| Bulk share | Each individual share committed separately | One outer transaction for the batch; all item locks acquired in UUID order. Per-item events follow the batch commit; one existing general sync hint follows them. |
| Collection assignment on an existing cipher, including both bulk collection aliases | Single-item writes and revisions atomic; bulk access checks precede their transaction | Fence current confirmed membership and destination authority, then lock/reload sorted ciphers and recheck permissions inside the same transaction. |
| Personal folder/favorite partial update | Writes atomic; checks before the transaction | Locked existence/access and folder checks join the writes. |
| Bulk folder move | Writes atomic; selection and folder validation outside | Reload and authorize every item and validate the destination inside the transaction. A missing/inaccessible item rolls back the whole request. |
| Personal import | One transaction for all folders, ciphers, relationships and revisions | Retained. Imported data validation still precedes the transaction; row-dependent checks join it. |
| Organization import | One transaction; membership taken from an earlier request guard | Reload and hold confirmed membership in the transaction. Fence the actor membership before recomputing current collection/grant, import, Manage and collection-creation authority; collection lookups themselves are plain reads. |
| Attachment reservation, correction and direct deletion | Row plus revisions atomic; checks before that boundary | Lock the parent before loading attachment metadata and checking access. A disappeared v2 reservation cannot be reinserted by an upload size correction. Delete rows/revise first; remove bytes after commit. |
| Single cipher trash/restore/hard delete | Each item and revisions atomic; old model checked before the boundary | Lock/reload, check current deletion or restore authority, change rows and revisions in one transaction. Hard deletion returns byte cleanup work from the transaction. |
| Bulk trash/restore/hard delete/archive/unarchive | Each item committed separately | Shared SQL coordinator applies all items or none. Locks are sorted/deduplicated. Bytes, events and existing notification types remain after commit. |
| Personal purge | Cipher and folder deletes committed separately | All cipher, attachment/link, folder and revision changes commit in one transaction; selected items are locked and their current personal ownership rechecked. Attachment bytes are removed afterwards. |
| Organization purge | Already one SQL transaction, bytes afterwards | Hold and recheck confirmed owner authority in that transaction; lock selected items before reading My Items assignments. Bytes still follow commit. |
| Folder edit/deletion | Folder, links and revision already atomic; edit loaded an old model | Reload under the folder write lock before renaming or deleting; shared assignment locks prevent using a removed folder. A waiting rename cannot reinsert a deleted folder. |
| Send create/reservation | Save and owner revision atomic (PostgreSQL CTE or transaction) | Policy and reservation checks join an outer transaction. |
| Send edit / password removal | Save atomic but old model could overwrite a count or recreate a removed Send | Lock/reload in the write transaction. `access_count` is excluded from update changesets; only the conditional increment changes an existing count. |
| Counted Send access | Conditional count+revision atomic; earlier validity/content reads outside | Reload under the Send row lock. Recheck current validity and file ID before consumption; the increment also predicates disabled, expiration and deletion state. |
| Send deletion | Send+OTP rows atomic; file bytes removed before SQL | Commit Send+OTP deletion and owner revision first, then remove bytes. Emit the committed deletion hint/event even on cleanup error; return that error. |
| Scheduled trash/Send purge | Lists due models and later deletes them without rechecking | Lock/reload each current row and recheck its deadline before SQL deletion; clean bytes after commit. |
| Bulk collection access/grants | Each collection and each group/direct grant saved in a separate transaction | One outer organization transaction reloads confirmed authority and all destinations; every grant and revision commits together, with collection audit events after commit. |
| Organization and collection creation | Organization/membership/collection or collection/grants committed separately | One outer transaction for the related rows and revisions. The creation event follows commit. |

## Conflict and authorization contract

For existing cipher edits and shares carrying a parseable `lastKnownRevisionDate`, compare the client and freshly
loaded server timestamp **at millisecond precision for equality**. The former whole-second tolerance could accept
both rapid edits. Each successful row save now advances its wire millisecond, even when the process clock is behind
the stored value. This is a logical counter with a one-millisecond minimum step, not a sleep under database locks.
There is no finite theoretical bound on its lead: from the last time the clock caught up, the lead is bounded by the
number of saves to that cipher in milliseconds, less elapsed time, plus writer clock differences. The lead decays
when writes slow below 1,000 per second; sustained rates above 1,000 saves per second on one cipher are outside the
supported workload. A clock step backwards can also create a lead until wall time catches up. Writes are not rejected
or clamped, since either can defeat monotonic conflict detection.

A stored revision more than one second ahead of the local clock increments the process-local
`revision_lead_total` observation counter. At most once per 60 seconds the warning logs the lead and cumulative count,
without item IDs, users or payloads. It counts save attempts, including attempts later rolled back, rather than committed writes.
Restart resets this counter; it is currently available through that warning,
not a metrics endpoint. OBS-02 owns exporting it, and DB-07/AVL-03 own consuming the skew signal. Unit tests cover the
threshold and rate limit. Baseline tests cover a rapid burst, clock catch-up after a pause, and continued writes with
a far-future stored revision.

Collection-bearing cipher hints use the later of wall time and the cipher revision plus one **wire millisecond**.
Their timestamp must remain strictly newer after JavaScript Date parsing, including when the cipher is ahead of the
clock. Notification types, recipients, order and post-commit timing are unchanged; no general revision-floor mechanism
was introduced.
Two edits from the same revision serialize on the cipher: one commits, the other gets HTTP 400
with the existing out-of-date/resync message. A client can resync and submit a new edit. No edit is replayed by the
server. Imports ignore supplied old item revisions because they create new IDs. Omitted or malformed revisions retain
the legacy unconditional-edit behavior; valid concurrent blind edits serialize with the later writer winning.

The normative PostgreSQL **coordinator/parent-row** lock order for DB-06 and subsequent account rotation is:

1. Organization parent rows, in organization UUID order, for administration only, using `FOR NO KEY UPDATE`. Stronger `FOR UPDATE` is reserved for organization deletion.
2. Membership rows (`users_organizations`), in membership UUID order, before object locks.
3. Ciphers, in cipher UUID order for a batch, before their folder references or attachment metadata.
4. Folders and folder references; bulk move takes all selected cipher locks before the shared folder reference.
5. Sends and their OTP children; attachment rows and cipher companion rows remain subordinate to their cipher parent (a separate attachment sweep orders by attachment ID).
6. Emergency-access rows.
7. Account rows (`users`) **last** among parent rows, at `FOR NO KEY UPDATE` strength, with revision recipients deduplicated and ordered by **user UUID**, before commit.
8. Sub-account rows (devices, passkeys, signature key pairs, two-factor), after their owner's account lock.

This is an order of conflicting coordinator/parent locks, not a claim that every SQL child write is globally sorted
by table. Cipher attachment, favorite, archive and folder/collection-link writes occur after their own cipher parent;
per-cipher deletion can remove those children before locking a later cipher or deleting folders during personal purge.
Collection/group administration and grant writes run under the organization/membership fence. Existing folder-batch
queries do not promise a folder UUID sort. New cross-object coordinators must not assume otherwise.

DB-06 does lock `users` rows on PostgreSQL. `transaction_then` calls `User::write_revisions` after the body:
multiple recipients are locked with ordered `FOR NO KEY UPDATE`, then updated; one recipient is locked by its UPDATE.
The PostgreSQL `WriteWithRevision` fast path of counted Send access also updates/locks its owner row in the same
statement after the Send, rather than waiting for the deferred revision flush, and acquires no later parent-object lock.
Since DB-05, Send and personal-attachment saves use the deferred flush, which compares the account key. Foreign-key checks may also take compatible
`KEY SHARE` references on accounts while inserting children; they do not replace the final revision write lock.

An account-first transaction is allowed only when it subsequently touches sub-account rows and revises only that
account. Taking an account lock first and then memberships or vault objects can deadlock with an edit holding those
rows and waiting for its revision write. DB-05 must follow the membership/object sweep and use a non-key-changing
account UPDATE under `FOR NO KEY UPDATE`; its rotation code remains outside this package. Second-factor removal
can revoke memberships, so DB-06 fences the user's memberships before its `FOR NO KEY UPDATE` account lock.

The account placement intentionally differs by engine. **MySQL/MariaDB lock sorted `users` rows first**, through
DB-04's `RevisionScope` prelock, then run the body; this prevents foreign-key lock upgrades and establishes the
post-wait mutation snapshot, including statement-based binary logging mode. PostgreSQL retains its authority/object
fences followed by account revision writes and their FK-compatible `NO KEY UPDATE` locks. **SQLite uses
`BEGIN IMMEDIATE`**, so its writer lock serializes the body and revision flush without row-lock ordering. A caller
must use the engine's existing transaction mechanism, not impose PostgreSQL's users-last order on InnoDB.

Ordinary organization edits take `FOR NO KEY UPDATE` on all of the actor's existing memberships before the first
cipher lock; the dependent CTE completes those fences before locking the cipher. Bulk plans inspect all requested
cipher IDs before choosing the personal fast path. Personal-only edits query and lock only `ciphers`, with the same
number of database round trips as before this fence change. If a deletion invalidates a selected personal row before
its lock is obtained, one fresh existence read returns the existing missing-item HTTP 400 (`Cipher doesn't exist`);
retrying the same edit also returns 400. This retains the pre-review DB-06 missing-row behavior while preventing
stale-model resurrection. A transfer leaving an existing row instead rolls back with the exact temporary 503 response
and requires a fresh request and authority plan. The exceptional existence read adds one round trip only on this
invalidated-lock path. No mutation callback is replayed and no new authority fence is acquired after an object lock.
A held-delete test proves 400 on the waiting edit and retry, no cipher row, no open transaction and subsequent
request recovery; the previous immutable binary fails that same test with 503.

Organization/collection/group administration first locks organization parent rows with `FOR NO KEY UPDATE`, then all
memberships of those organizations with `FOR NO KEY UPDATE`. This intentionally costs O(organization members): it
fences deleted and changed grants and groups without locking each grant chain. Administrative membership insertion takes the same explicit parent gate. Foreign-key `KEY SHARE` references remain
compatible with this gate, preventing the member/provisioning insertion cycle caused by `FOR UPDATE`. Targeted membership
operations take that organization gate and the target membership. Direct grant insertion/removal independently
fences its target membership before changing a grant. On PostgreSQL, ordinary item edits, creation, sharing, imports and bulk collection assignment never lock the organization parent or other actors' memberships; creation/sharing/import/assignment use `OrganizationActor`, while existing-item edits acquire the same actor fence through their locking query. Row ordering is
independent of revision recipients, which remain deduplicated and ordered by user UUID.

For the vault mutations in the inventory, reads after waiting see current committed rows at READ COMMITTED.
An access revocation or item deletion that commits first is observed and denied. A mutation already holding its authority fence commits before conflicting revocation can
commit; the next mutation is denied. Hard deletion cannot be undone by an old model. Full content edits refuse a
trashed item after checking access; favorite/folder partial edits, moves, sharing and attachment operations retain
their existing support for trashed items. Scheduled trash/Send purges lock and reload the listed row and recheck
its current deadline, so an intervening restore or expiry extension survives.

SQLite retains DB-04's `BEGIN IMMEDIATE` writer lock. InnoDB retains its ordered user-scope prelock before the first
mutation read. `RevisionScope::Ciphers` resolves the union of owners, organization members and actor for mixed-item
batches rather than extending the lock set item by item. PostgreSQL transactions batch `BEGIN` and
`SET LOCAL lock_timeout = '5s'` in one round trip. The setting expires at commit/rollback, including pooled reuse.
This includes leased job handler transactions: a timed-out item rolls back, and handlers such as Send purge log
and continue to later items; JOB-05 owns retry. The job store's separate transactions keep their own ten-second
lock timeout. JOB-04's ten-second idle timeout and run mark remain specific to leased handler transactions.
This is a per-lock acquisition deadline, not a statement or HTTP deadline. A request may wait for several distinct
locks. Other unconverted routes listed in the hand-offs can make multiple transactions; bulk collection access
updates now use one outer transaction for all collections and assignments. `DbPool::get` also has a configured `DATABASE_TIMEOUT` for waiting on its permit and for native pool
checkout; it provides no aggregate request budget. SQL execution, database I/O and the number of acquired locks are
not bounded by this setting, so there is **no finite end-to-end latency guarantee under arbitrary contention**.
A client deadline or disconnect must be reconciled as an uncertain outcome; automatic replay is still forbidden.
A timeout or detected deadlock rolls back the whole operation and returns IAM-04's HTTP 503, `Retry-After: 5`,
`{"error":"temporarily_unavailable"}` and no-store. Validation and permanent-error statuses are preserved.
There is no automatic retry
of a mutation or an uncertain commit. DB-04's bounded pre-write scope-growth retry is unchanged.

## Sends and bytes

The Send row lock covers the current content and lifetime checks through counted access. The SQL increment itself
also checks the maximum and validity, so direct model callers cannot count an old disabled/expired/deleted snapshot.
The increment uses the stored count, not the in-memory count. The update changeset used by owner edits and account rotation never overwrites
an existing row's count. DB-05 owns the rotation transaction and its existence fence. One-use text access and file URL grants consume at most one use; a failed URL generation after
commit can consume it without delivering a usable URL, as before. Token issuance does not consume a use. Existing
recipient access tokens keep their established lifetime.

Attachment SQL rollback leaves previously stored bytes unchanged. Reservations still precede upload: a crash after
reservation commit but before storing bytes leaves a detectable reserved row without bytes. A crash after writing
bytes while another transaction deletes the row can leave orphaned bytes. Hard delete/purge/Send delete first withdraw
new row-based access, then remove bytes. If SQL rolls back, cleanup never starts; if the process dies after commit,
or object removal fails, unreferenced bytes can remain. Previously issued download URLs retain their existing expiry.
Concurrent byte writes to the same reservation are not serialized by the completed metadata transaction.
Bulk hard deletion attempts cleanup for every committed item even after a byte error, sends all committed item hints/events and the final sync hint, then reports the first cleanup error. Send deletion likewise emits its committed deletion hint/event even when cleanup fails.
No object store, mail, push or notification call is made inside these SQL transaction bodies. Durable byte cleanup,
reservation completion state and orphan reconciliation remain FIL-03/FIL-04 work; no SQL transaction can roll object
storage back.

## Compatibility

* Cipher revision checks use exact wire milliseconds, replacing the permissive two-second window. Concurrent clients
  with stale revisions must resync. Clients that omit a revision retain serialized unconditional edits.
* Full content editing of a trashed cipher is rejected until restore, after access checks. Partial favorite/folder, move, share and attachment routes retain trash compatibility.
* Bulk operations are all or nothing, including invalid or inaccessible item IDs. The old personal move route could
  move a subset and then return an error; it now leaves the entire batch unchanged. ID-list trash/restore/archive/move batches deduplicate item IDs. Bulk result ordering follows UUID
  lock order where the old JSON set already supplied no stable order.
* A failed My Items collection provision now rolls membership confirmation back: the member remains accepted with its previous key, rather than becoming confirmed despite the error. No confirmation hint is sent.
* Bulk collection-access grants commit as one batch instead of one transaction per collection/grant. A later failure leaves all grants and revisions unchanged, and collection audit events follow the batch commit.
* SQL outages and transient contention at these shared transaction boundaries return the IAM-04 503 shape instead
  of a misleading 400. SQLite's unknown storage errors retain IAM-04's conservative temporary classification.
* A personal edit interrupted by an ownership transfer returns the temporary 503 response so a new request can plan current authority locks. A concurrent hard deletion retains the missing-item 400 response on both the waiting edit and retry.
* Administration serializes per organization through its gate and membership fences; member writes wait while broad administration holds them.
* Large group, collection and bulk-access edits, and organization purge, can hold these locks longer than the five-second acquisition deadline and cause concurrent member writes to return the retryable IAM-04 503. Import can delay administration, which then holds up other members. Waiting requests retain pool connections, so pool exhaustion can also delay users in other organizations. Bulk collection assignment now fences only its actor and selected items on PostgreSQL.
* File Send cleanup failure is reported after its SQL deletion, rather than ignored. A rollback preserves its bytes.
* Ordinary success payloads, notification types, Send token lifetimes and database selection are unchanged. No public
  provider selector, migration, new dependency or protected configuration file was introduced.

No migration is needed. The contention contract requires every active writer to run this package; an older writer
can still check a stale model before its write and overwrite a newer edit. Rollback restores that earlier behavior.
An older binary can also replace a future logical cipher date with wall time, causing clients holding the newer date
to ignore older item hints until full sync. Inspect the skew warning before rollback and account for client resync;
there is no automatic data repair or timestamp rewrite on upgrade or downgrade.

## Behaviour under overload and long administrative changes

Broad organization/collection/group administration takes the organization gate and every existing membership row.
While it owns those fences, other members of that organization cannot write organization items: ordinary editors,
creators, sharing and import need their own conflicting membership fence. Administration serializes per organization.
Targeted membership scope locks only its target, and ordinary item/import actor scopes do not themselves acquire
this broad gate. The earlier tens-of-milliseconds to about 100 ms administrative measurements with 1,000–5,000
memberships used small grant lists; they do not bound operations that change many grants. Reviewer's single debug-build
runs at 1 ms database latency and at most 25% host CPU busy measured member pauses of 3.1 s for a group edit with
1,000 members, 4.8 s for a collection edit with 1,000 users, 6.6 s and six 503s for a group edit with 2,000 members,
and 10.2 s and six 503s for a collection edit with 2,000 users. The base left members unaffected in all four cells.
Bulk-access edits use the same broad fence and per-grant work. Organization purge retains the gate and every
membership for its full item-dependent transaction, measured at 6.614 seconds for 3,000 items on a quiet host.
A single large administrative request can therefore exceed the five-second per-lock wait without host overload.

Bulk collection assignment previously held the same broad fence. At `321d0de4`, the reviewer's four alternating
runs per variant (500 items, 1 ms latency, 1,000 extra members, six paced writers, host 30–50% busy) produced
503s in all four head runs, with 6–10 successful member writes, against 0/4 runs with 503 and 125–130 successes
on base. Actor scope produced 0/4 runs with 503 and 121–127 successes. This round applies that scope: PostgreSQL
holds only the actor's ordered memberships and selected cipher parents; destination authority still cannot change
until commit. MySQL/MariaDB retain their ordered prelock of all organization revision-recipient accounts, and
SQLite retains `BEGIN IMMEDIATE`. The PostgreSQL throughput improvement is not a claim of reduced writer
serialization on those engines.

Waiting writers keep pool connections. In the reviewer's pool-10 / 14-writer case, an unrelated user's folder read
took up to 4.9 s on head against 16 ms on base. Exhaustion can affect other organizations sharing that process's pool;
organization-level fences do not isolate pool capacity. A 1,000-item import at 1 ms took 12.8 s while one group edit
returned a 503 after 5 s and some members waited up to 5 s; base administration took about 100 ms. These are
bounded observations, not throughput or latency guarantees.

Under host CPU saturation and continuous concurrent administration, waits compound into an organization-wide convoy.
The bounded interleaved hunt reproduced a convoy in **five of eight head replays**, against **zero of four base
replays**. Head served 72,361 requests with **49 typed lock-timeout 503s** and four distinct ownership-plan 503s;
base served 57,943 requests with no 503. Every stalled head replay had weighted host CPU busy of at least 90%.
The table below compares one high-load base replay (98.4% host CPU) with the mean success count of three stalled
head replays (98.3–99.6% host CPU). All use a 35-second observation and pool 24 / 1,000 additional memberships.
Head latency entries pool successful requests from those three replays; success counts are rounded means. This unseeded closed-loop workload also revokes access and deletes items, so legitimate 400 outcomes affect
successful-request counts. No sync/read route is included; these are writes only.

| Route | Base successes / 35 s | Head successes / 35 s | Base successful p50 / max, ms | Head successful p50 / max, ms |
| --- | ---: | ---: | ---: | ---: |
| Member item edit | 615 | 187 | 84 / 4,839 | 321 / 3,092 |
| Member organization create | 531 | 179 | 87 / 1,707 | 350 / 3,358 |
| Member move | 387 | 53 | 28 / 671 | 341 / 3,580 |
| Personal create | 151 | 103 | 33 / 518 | 41 / 679 |
| Organization import | 319 | 48 | 62 / 1,050 | 653 / 3,505 |
| Personal purge | 136 | 89 | 207 / 998 | 361 / 1,708 |
| Group administration | 515 | 12 | 79 / 1,301 | 5,792 / 8,702 |
| Collection administration | 144 | 6 | 107 / 1,755 | 5,316 / 6,856 |
| Membership administration | 938 | 17 | 49 / 1,445 | 5,622 / 10,057 |
| Bulk collection access | 43 | 6 | 530 / 4,627 | 5,277 / 9,357 |
| Organization purge | 4 | 2 | 4,270 / 6,064 | 6,729 / 9,245 |

Base degrades gradually in these conditions and keeps making substantially more progress without organization-wide
lock timeouts; the changed fences create a **regression in overload behaviour accepted for DB-06**. Lower-load
original SWEEP/STARVE/STRESS repetitions, clean full-workload extended cells, and the four final loop-removal replays
at 51–59% host CPU had no lock-timeout 503. Historical statements of zero deadlocks/503s refer only to their named
workloads, build, repetition and observed load. They are not a general starvation or latency claim. The cause of
five-second-plus holds at saturation was not isolated, and purge versus import versus host pressure was not separated.

Follow-up: **Reduce long administrative lock scope** — dedicated gate-plus-actor purge scope with snapshot-scoped
shared-link cleanup; an affected-cipher locking plan for collection deletion; and reducing per-grant round trips.
Actor fencing for bulk collection assignment is implemented in this round. Set-based purge/import work follows if measurements still justify it. The lock inventory and unimplemented
options below are the hand-off. This package retains the proven current fences, atomicity and five-second lock deadline.

## Evidence

Tests use synthetic accounts and isolated harness databases. `compound-mutations.test.mjs` runs on SQLite,
PostgreSQL and MySQL/MariaDB. Row-specific triggers fail a write after earlier companions have been written. The test
asserts the original cipher, attachment key/name, folder, favorite, revisions and import/collection rows, then removes
the trigger. Other tests race two client revisions, owner edits against recipient Send increments, one-use requests,
and deletion against edits. PostgreSQL's `compound-races.test.mjs` deterministically holds an edit before its lock,
commits deletion or membership/direct/group revocation, and then verifies the waiting edit is rejected.
The purge probe also holds the row-dependent lock, commits a change of item ownership or owner status, and checks
that purge uses current authority while preserving the excluded rows.

DB-01's existing PostgreSQL proxy suite cuts each recorded statement, including COMMIT, on own edits, shared edits
with overlapping grants and deletion. It also cuts compound attachment edits, imports and organization/collection
creation. File Send interruption now asserts that SQL rollback preserves bytes. Counted-access interruption proves
that losing a statement before COMMIT rolls back the count, while losing the COMMIT acknowledgement leaves it consumed.

`tools/fault-environment/run.sh compound` starts two replicas against one PostgreSQL database. A trigger pauses a
compound edit after its cipher/folder writes and inside the favorite statement; the test kills its application process
and database session, then reconciles the pre-recorded ambiguous operation against the other replica. It restarts the
process, races two edits across replicas, and races one-use Send access across both replicas.

### Original implementation validation (historical)

Local runs used macOS arm64, Node.js 24.15.0, Rust 1.100.1 (Homebrew), synthetic accounts and Apple `container`
for one database at a time (2 CPU / 2 GiB per database). Harness images were PostgreSQL 18.7, MySQL 9.7.4 and MariaDB 12.3.3; SQLite used the system-linked backend. Build environment:

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4
export PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib
export MYSQLCLIENT_LIB_DIR=/opt/homebrew/opt/mariadb-connector-c/lib MYSQLCLIENT_VERSION=3.4.8
```

| Check | Result |
|---|---|
| `cargo test --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | 281 unit tests and 41 integration tests passed; 7 opt-in unit tests ignored. |
| `cargo test --features sqlite,mysql,postgresql` | 273 unit tests and 41 integration tests passed; 7 opt-in unit tests ignored. |
| `cargo test --features sqlite` | 253 unit tests and 38 integration tests passed; 2 opt-in unit tests ignored. |
| `cargo test --features mysql` | 204 unit tests and 22 integration tests passed; 2 opt-in unit tests ignored. |
| `cargo test --features postgresql` | 220 unit tests and 23 integration tests passed; 6 opt-in unit tests ignored. |
| `cargo clippy --workspace --all-targets --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | Passed without warnings. |
| `cargo fmt --all -- --check`, `shellcheck tools/fault-environment/run.sh`, targeted `typos` | Passed. |
| Full, before final import lock: `VW_BASELINE_BIN=<built binary> VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh sqlite` | 111 passed, 33 platform/opt-in skips; zero failures. |
| Full, before final import lock: `VW_BASELINE_BIN=<built binary> VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh postgresql` | 260 passed, 27 platform/opt-in skips; zero failures in 243 seconds. Includes every-statement interruptions and committed-reply loss. |
| Full, before final import lock: `VW_BASELINE_BIN=<built binary> VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh mysql` | 112 passed, 32 platform/opt-in skips; zero failures. |
| Full, before final import lock: `VW_BASELINE_BIN=<built binary> VW_CONTAINER_RUNTIME=apple tools/standalone-baseline/run.sh mariadb` | 112 passed, 32 platform/opt-in skips; zero failures. |
| Final binary: `tools/standalone-baseline/run.sh <backend> --test-name-pattern=DB-06` on each of the four backends | Seven portable DB-06 cases passed on each backend, plus five PostgreSQL-specific cases; zero failures. |
| Final S3 binary: `VW_BASELINE_FILE_STORAGE=s3 tools/standalone-baseline/run.sh sqlite` | Seven file cases passed; one backend-specific case skipped; zero failures. |
| Final S3 binary: `VW_BASELINE_FILE_STORAGE=s3 tools/standalone-baseline/run.sh mysql --test-name-pattern="DB-04 organization purge"` | Passed: member login and folder write complete while S3 cleanup is paused (180 ms / 10 ms). This existing probe is MySQL-specific; the PostgreSQL selection skips it. |
| `tools/fault-environment/run.sh compound` with the final binary and Apple runtime | Passed: killed writer, unchanged rows on B, cross-replica 200/400 edit conflict, 200/404 one-use Send, count 1. |

The feature tests used the development profile with debug information disabled; their feature sets match CI.
They did not rerun the CI Linux/MSRV toolchain matrix locally. The `iam06` suite was not run.

The full local four-backend results above used the binary before the final organization-import destination lock.
After that last change, the final binary passed the focused `DB-06` baseline suite on all four backends, including a
new deterministic import-authority revocation test on PostgreSQL. The final Rust feature matrix, S3 checks and
compound fault scenario also use the final source. CI's complete four-backend matrix on the pushed head must pass as the
final complete-matrix evidence; local pre-change results are not claimed as a final-head full run.

### Client revision audit

The audit read Bitwarden clients commit
[`625c544e50d43e92ac57b0a162b49cd07e67bed5`](https://github.com/bitwarden/clients/commit/625c544e50d43e92ac57b0a162b49cd07e67bed5).
It did not run a real client. The client [copies the stored cipher revision into its edit request](https://github.com/bitwarden/clients/blob/625c544e50d43e92ac57b0a162b49cd07e67bed5/libs/common/src/vault/models/request/cipher.request.ts#L59),
so UTC/offset normalization and exact wire-millisecond comparison allow a fresh round trip. A valid revision that
becomes stale still requires resync. [Cipher hints are ignored when the local revision is greater than or equal to the hint](https://github.com/bitwarden/clients/blob/625c544e50d43e92ac57b0a162b49cd07e67bed5/libs/common/src/platform/sync/core-sync.service.ts#L155).
The collection-hint test captures the actual websocket frame and compares parsed milliseconds, including a stored
revision one day ahead. It does not weaken the existing BUS-01 strict-newer assertion.

The client [samples local time at full-sync start and stores that time on completion](https://github.com/bitwarden/clients/blob/625c544e50d43e92ac57b0a162b49cd07e67bed5/libs/common/src/platform/sync/default-sync.service.ts#L144),
and [compares only the account revision with its last-sync watermark](https://github.com/bitwarden/clients/blob/625c544e50d43e92ac57b0a162b49cd07e67bed5/libs/common/src/platform/sync/default-sync.service.ts#L260).
A future cipher or hint timestamp alone does not advance that watermark or create a full-sync loop. DB-04's separate
account-revision clock-skew limit remains. This is a source audit, not client interoperability qualification.

### Original query and concurrency observations (historical)

Before the membership-fence follow-up, the round-trip snapshots retained one commit per SQL mutation. Personal create/edit/folder/favorite totals
remain 16 / 19 / 24 warm round trips. Shared edits cost 38 instead of DB-04's 27, independent of the measured 2 or 11
recipients: the added queries hold membership, group and collection authority through commit and reread the affected
audience. This is a PostgreSQL standalone cost of the narrower row-lock design. It avoids a new user-wide prelock but
is not a remote-latency budget pass. Attachment reservation is 14 instead of 12 round trips; a checked upload is 11
instead of 8. File Send reservation is 8 instead of 6; a counted grant is 6 instead of 3. BEGIN/COMMIT and the fresh
locked reads account for those differences. Byte transfer still runs outside the transaction.

DB-04's one-account and concurrent-actor probes passed with zero failures. In the full PostgreSQL run, same-account
favorite edits achieved 1,030 requests/s and alternating shared/personal edits 743 requests/s; organization creates
achieved 317 requests/s and mixed organization creates/edits 376 requests/s. These are finite local functional-load
samples, with other local work in progress, not latency or capacity qualifications.

### Mutation runner

`python3 tools/standalone-baseline/compound-mutants.py` applies, builds and tests one changed production source at a
time, restores exact source bytes and rebuilds production afterwards. The MySQL/PostgreSQL client library build
settings above are needed on this machine. The original campaign killed 18 mutants; the expanded campaign and
current survivors are recorded in [Expanded mutation evidence](#expanded-mutation-evidence) and the machine-readable
[`compound-mutants.results.json`](../../tools/standalone-baseline/compound-mutants.results.json).


## Known limits and hand-offs

A follow-up to IAM-04 must make **legacy cipher permission reads** uniformly return the storage-outage response.
The new locking queries return typed errors, but existing wrappers below can still turn a connection cut into a
panic/HTTP 500 or a permission-style HTTP 400 instead of HTTP 503. DB-06 deliberately leaves that read-helper API
refactor to that follow-up; it does not claim uniform outage classification for every legacy read.

| Existing authoritative helper | Failure behavior and why it does not supply an access grant |
|---|---|
| `Cipher::get_user_collections_access_flags`, `Cipher::get_group_collections_access_flags` | `expect` panics on failed SQL; no permission result is returned. |
| `Cipher::is_in_full_access_org` → `Membership::find_confirmed_by_user_and_org` | An error becomes `None`, removing this full-access candidate. Later grant reads either prove an independent grant or fail; a lost connection cannot commit a write. |
| `Cipher::is_in_full_access_group` → `Group::is_in_full_access_group` | An error becomes `false`, removing the group-wide grant. |
| `Cipher::is_my_items_only` / `Cipher::is_personal_to_another_member` → `CollectionCipher::find_my_items_owners_if_only` | Failed SQL panics; it is never interpreted as "not personal". |
| `Collection::is_writable_by_user`, `Collection::find_by_uuid_and_org` | Empty/absent results remove the destination collection or its write grant and can yield an invalid-collection/permission refusal. |
| `Cipher::get_collections`, `Cipher::get_admin_collections`, `Cipher::get_accessible_collections` | Legacy empty fallbacks can hide the failed read; subsequent required SQL or COMMIT on the lost connection fails. |
| `Attachment::find_by_id`, `Favorite::is_favorite` | A failed read becomes missing/false. An attachment lookup can refuse the operation or be skipped as missing; later SQL/revision flush/COMMIT still fails on the lost connection. |
| `Folder::find_by_user`, `Cipher::find_owned_by_user`, `Cipher::find_by_org` | Legacy loading helpers panic on failed SQL; they supply import/purge inputs, not grants. |

`compound-races.test.mjs` cuts the connection at the direct/group grant projection, full-access membership, full-access
group and My Items-owner reads inside a real edit. It requires a failing response, unchanged name and item revision,
unchanged member revision, and no folder/favorite change. The existing every-statement proxy tests additionally cut
own/shared edits after writes and require original rows and revisions. Error returns roll back at `transaction_then`;
a panic or cancelled request drops `DbConn`, whose existing cleanup rolls back the open connection before pool reuse.
A failed connection cannot execute or acknowledge COMMIT. These are fail-closed/atomicity results, not a claim that
legacy error statuses meet IAM-04. No new production database-result `expect` or `unwrap` was introduced.

The following missed-hint paths predate DB-06: single folder move, archive/unarchive, and direct attachment
reservation/deletion call `send_cipher_update` with `collection_uuids = None` and unchanged `cipher.updated_at`.
The pinned client's `>=` comparison above can ignore these hints; another logged-in device then does not refresh
that item until its next full sync. This conclusion comes from reading client source, not running a real client.
BUS-05 or a BUS-01 follow-up owns the correction. BUS-04 owns transport across replicas, not these hint semantics.
The unchanged pre-commit/account-sync timing gap is documented in [DB-04](DB-04-revisions-with-data.md):
a sync starting after the assigned revision but before COMMIT may read old data and retain a later local watermark.

DB-05 owns key rotation and its account-version fence; `accounts.rs` is untouched. BUS-04 owns notification transport
and member-removal notification ordering; the DB-01 member-removal fixture remains at its current behavior here. FIL-03
owns durable incomplete upload/delete recovery. DB-07 owns failover, authority and connection retirement. DB-04's
statement-based InnoDB isolation, revision clock-skew and membership-prelock performance limits remain as documented
there; this package does not change transaction isolation or binary logging configuration. These tests establish
standalone SQL behavior and the specified two-replica scenarios, not a failover or multisite release gate.

## General fault-suite follow-up

The first PR run exposed a validation omission: local testing ran the new compound scenario but did not run the
existing general and shared-storage fault suites against the final binary. The general failures were not missing
HTTP responses. The ledger intentionally classifies every complete 502/503/504 response as `ambiguous-no-response`;
that policy remains unchanged. Captured server logs showed no panic, and response records contained HTTP 503.

A local comparison used `origin/main` at `11988fa6` and PR head `8e6a5629`, with identical original general-scenario
assertions and additional response capture in the disposable comparison source. PostgreSQL restart and read-only
writes returned HTTP 400 with the standard error envelope and message `Error saving cipher` on main. Terminating
the session after the cipher insert returned HTTP 400 with message `Error adding favorite`. These replies had
`Cache-Control: no-cache, no-store, max-age=0` and no Retry-After. The head returned HTTP 503 with exactly
`{"error":"temporarily_unavailable"}`, `Retry-After: 5` and the same no-store cache header in all three scenarios.
This response change applies to standalone deployments and every `DbConn::transaction` / `transaction_with_revision`
caller, including DB-04's converted paths, not only the new DB-06 coordinators.

The updated scenarios assert the entire 503 shape while retaining the ledger's ambiguity classification. After
recovery they independently query PostgreSQL to prove the attempted rows absent, the user revision unchanged and
no replica transaction left open. They then retry the same payload, require one stored row, and reconcile the
successful retry. The original ambiguous attempts become `ambiguous-superseded` in the final ledger; absence before
retry is separately recorded as `rollback-observed`. Nothing treats a 503 as permission to replay without that
state check.

The transaction mapper reuses IAM-04's existing classifier. Newly promoted cases at these boundaries are Diesel
`ClosedConnection`, `SerializationFailure`, `ReadOnlyTransaction` (including PostgreSQL 25006),
`BrokenTransactionManager`, `RollbackErrorOnCommit`, and pool/checkout failures. Unknown database errors with
SQLSTATE classes 08, 40, 53, 57 or 58, or states 55P03, 70100, HYT00 or HYT01, are temporary. PostgreSQL
`UnableToSendCommand` is temporary only without SQLSTATE and with the recognized libpq disconnected-message form.
MySQL generic/no-state errors require the established disconnect, lock, shutdown or read-only diagnostic prefixes;
On non-MySQL backends, unknown errors without SQLSTATE retain the conservative temporary classification. Other typed/validation errors
keep their original status. A new mapper test covers stale/validation/permission statuses and unchanged bodies,
unique/foreign-key/not-null/check violations remaining 400, and the transient kinds becoming 503.

Two shared-storage expectations encoded hazards this package removes. During a paused Send object deletion, main
still exposed the row; DB-06 returns 404 because SQL withdrawal has committed, while an already issued object URL
can still read bytes until cleanup finishes. In the deleted-reservation race, main could reload an earlier attachment
snapshot and recreate its metadata during upload size correction; DB-06 rejects that waiting upload with HTTP 400,
keeps the row absent and writes no new bytes. The v2 route already required an existing reservation before DB-06:
an upload arriving after deletion was refused. Only the intervening deletion race changes. Ordinary reserve/upload,
size correction, and retry with a still-existing reservation remain covered; a deleted reservation requires a new
reservation and ID. This does not remove a supported flow for uploading without a reservation.

The first general-fault follow-up, before the membership-fence review below, used the same production binary (the only Rust addition was a mapper test):

| CI fault-job command | Result |
|---|---|
| `run.sh scenarios`, local and loopback S3 | Each: 12 passed, one Linux trust-dependent push case skipped; zero failures. |
| `node --test tools/fault-environment/iam04.test.mjs` | 2 passed. |
| `run.sh shared-storage`, local / loopback S3 | 19 passed, 6 skips / 21 passed, 4 skips; zero failures. Skips require S3 or a real external store. |
| `run.sh auth-state` | 10 passed. |
| `run.sh compound` | 1 passed. |
| `node --test tools/fault-environment/interrupt.test.mjs` | 1 passed; startup interruption cleans its database project. |
| `node --test tools/fault-environment/bus-03.test.mjs` | 11 passed using the matching compiled test executable. |
| Ledger and object-store qualification runner tests | 15 passed. |
| `cargo test --features sqlite,mysql,postgresql,s3 transaction_mapping_preserves` | New mapper test passed. |

`run.sh` in this table is `tools/fault-environment/run.sh`; `VW_BASELINE_BIN`, Apple runtime and an isolated evidence
directory were supplied to every suite. The Linux push trust case remains a CI check, not a locally established result.

The final fault evidence contains six `rollback-observed` records (three scenarios in each storage mode), each
proving absent attempted rows, unchanged revision and zero open replica transactions before retry. A scan of all
59 retained fault-suite server logs found no panic. The first follow-up full PostgreSQL baseline attempt had 259
passes, 28 skips and one timeout in the existing `a run doesn't wait for the one before it` scheduler/mail test
(294 seconds total). That exact fixture passed unchanged on an isolated rerun. No scheduler expectation or timeout
was changed.
The subsequent complete PostgreSQL run passed: 260 passed, 28 platform/feature skips, zero failures in 347 seconds,
including the unchanged scheduler fixture. The DB-06 focused suites also passed again on SQLite, MySQL and MariaDB
(seven portable cases on each; five PostgreSQL-only cases skipped). Formatting, shellcheck, targeted typos and
all-target clippy with the full CI feature set passed. No production logic or scheduler deadline changed in this
follow-up. The pushed-head Linux/full-matrix checks remain the final CI gate.


### Membership-fence review follow-up

The first DB-06 implementation held PostgreSQL SHARE locks on groups, group memberships, collections and grants
after locking the cipher. Review load exposed writer starvation and reversed lock orders. This round replaces that
chain with the membership-before-object order above. Held-at-write tests prove waiting direct/group grant removal,
member revocation/deletion, group/collection deletion, destination collection changes, folder deletion, and owner
revocation during organization purge. Other barriers prove revocation before bulk collection assignment (both route
aliases), current confirmed membership for save/import, deleted reservation reload, and new membership insertion.
The timestamp conflict and general-fault ledger contracts are unchanged.

The initial membership-fence measurements below precede bulk-access consolidation. Reviewer scripts were copied unchanged and run against standalone debug binaries with identical
`sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` flags and the same harness tree. PostgreSQL ran alone in
Apple container, 2 CPUs / 1536 MiB. Base was `11988fa6`. Runs were sequential, alternating base/fixed, two repetitions
of SWEEP and two of the 35-second mixed STRESS workload; the unseeded closed-loop workloads and host scheduling
limit throughput comparisons.

| SWEEP phase | Base group change p50 / max, ms (two runs) | Fixed group change p50 / max, ms (two runs) |
|---|---|---|
| 2 editor loops | 92/252; 14/214 | 22/144; 19/32 |
| 6 loops, 100 ms think time | 126/297; 11/76 | 16/153; 12/77 |
| 6 continuous loops | 125/440; 16/266 | 35/109; 28/343 |
| 12 continuous loops over 6 members | 265/552; 30/120 | 85/210; 123/979 |

In these two SWEEP repetitions, every phase completed with zero deadlocks, request timeouts or 503s. The
administrative writer drained in both fixed runs; this does not establish identical throughput to base. In the
same two historical STRESS repetitions, the mixed workload had zero deadlocks on both base and fixed, and zero 503s
on fixed. Fixed group deletion completed 20 and 13 requests (all
200), group edits 40 and 26 (all 200); the slowest requests were 8,710 and 13,019 ms. Base completed 793/435 group edits and 533/301 group deletions in the corresponding runs, all 200,
versus fixed 40/26 edits and 20/13 deletions. Each broad authority mutation serializes on the organization gate and
its membership fence, so closed owner loops make far fewer round trips through competing multi-transaction grant
updates. Base recorded eight database-message 400s in each run (collection assignment: `Error adding cipher to collection`;
bulk archive: `Error saving archive`). Fixed had zero such responses, panics or
other BAD results. Serialization and all-or-nothing boundaries have a material throughput cost under this extreme
18-loop mixed workload. These particular local runs did not reproduce the earlier starvation/deadlock failure. They establish neither a
capacity objective nor a production latency guarantee; the saturation regression below was observed later.

With one response-delay proxy, six human-paced editors and one group writer, at 10/20/40 ms database RTT, base group
p50 was 872/1,386/2,312 ms; fixed was 876/1,681/2,841 ms. Both completed all phases without failures. The earlier
review's uncoordinated single-run measurement of shared edits was 38 versus 27 RPCs and local medians about
18/13.6 versus 10.9/12.5 ms; it remains a historical observation, not a new benchmark. The first DB-07 merged-head proxy snapshots record 31 warm round trips for shared edits (2 members, overlapping group access, and 11 members), down from the first implementation's 38, versus base 27. In those uncontended proxy snapshots, personal edits remain at 19 warm round trips and explicitly assert no membership lock. This is a protocol count for that path, not an assertion that member writes cannot wait behind administration. The proxy counts protocol execute messages: BEGIN and transaction-local SET share one message and round trip, though they are two SQL commands.

The permanent large-organization fixture inserts synthetic memberships to exactly 1,000 and 5,000 rows. Group-change
fences lock one organization row and exactly those membership rows. Seven requests measured p50/max of 30.3/34.7 ms
at 1,000 and 105.0/135.5 ms at 5,000 on this host. Two regular-feature merged full runs measured 35.9/75.1 and 21.5/35.6 ms at 1,000, and 123.4/187.9 and 62.3/81.6 ms at 5,000. The final post-move focused run measured 127.2/266.7 ms at 1,000 and 95.5/114.0 ms at 5,000; shared-host timing varies substantially, so these are observations rather than a latency bound. In both cases an editor arriving while the administrative write was
held waited, then succeeded after commit. Ordinary organization edits lock only their actor's memberships (one in
these fixtures); personal edits lock no membership. Broad administrative fence cost is O(members), intentionally
paid on authority mutation to close missing/deleted-grant and membership-insertion races.


### Organization-gate hand-offs

A single pass over the organization handlers identified the following remaining repeated gate entries. These are
explicit follow-up scope, not converted here. Counts are for successful mutation paths on PostgreSQL; `N` is the
number of selected objects/members and `E` the number of eligible members actually changed. Rejections before a
model write can reduce the count.

| Route | Organization-gate transactions per request | Partial result and retry behavior |
|---|---|---|
| `DELETE /organizations/<org>/collections` | N, one `Collection::delete` transaction per collection | A later error leaves earlier collections deleted and later ones untouched. The identical retry **does not converge**: missing collections fail the permission/read helper or deletion helper before remaining IDs are reached. Retry must first reconcile and remove already-deleted IDs. |
| `DELETE /organizations/<org>/groups` | N, one `Group::delete` transaction per group | Same partial outcome. The identical retry aborts at the first already-deleted group (`Group not found`), so later groups remain. SQL DELETE itself being idempotent does not make this HTTP batch idempotent. |
| `POST /organizations/<org>/users/invite` | One organization transaction per invited email; additional user/invitation SQL and compensating deletion on mail failure | Earlier invitations can remain when a later address or mail submission fails. It is not a single batch commit. |
| `DELETE /organizations/<org>/users`; `PUT .../users/revoke`; `PUT .../users/restore`; `POST .../users/confirm`; `POST .../users/reinvite` | Up to N membership-save/delete organization transactions | These routes deliberately return per-member error results. Confirmation/restoration provision My Items inside the same organization transaction. Mail reinvites can perform no membership write. |
| `PUT /organizations/<org>/policies/<type>` activating Single Organization / Two Factor policy | E membership-save organization gates during enforcement; policy save is separate SQL | A later enforcement failure can leave earlier members revoked. First Personal Ownership enablement and its default-collection provisioning now share one organization transaction; enforcement of Single Organization / Two Factor remains a policy/account lifecycle follow-up. |

The two bulk deletion routes log their `CollectionDeleted` / `GroupDeleted` audit events **before** the individual
model deletion transaction. A SQL failure can therefore leave an event for an undeleted object; retrying only the
remaining IDs can duplicate that event. An event-store failure is logged and does not prevent deletion, so a
successful deletion can also lack its event. An identical retry stops at a missing object before generating another
event for that object and cannot repair a lost event. Neither route issues an explicit notification call; model user
revision changes commit per deletion. The follow-up must choose an atomic batch or explicit per-item results,
reconcile retry semantics, and move audit events after the relevant commit. This package leaves those routes unchanged.


### Bulk-access consolidation and final contention measurement

An instrumented repetition attributed the long request to
`POST /organizations/<org>/collections/bulk-access`: three collections, each with one group grant and four direct
grants, caused 18 separate transactions (3 × (collection save + group grant + 4 direct grants)). The first global
maxima of 8,710/13,019 ms did not retain route information, so their exact attribution cannot be recovered. The
repeat reproduced a 13,808 ms bulk-access request whose controller SQL span was 13,725 ms; the remaining 83 ms
includes header reads, pool checkout and HTTP/runtime overhead. Another controller span ran 18,571 ms after the
15-second client deadline had already expired. Repeated organization-gate waits dominated those spans. Native base
logs confirmed `ForeignKeyViolation` on `archives_cipher_uuid_fkey` and `ciphers_collections_cipher_uuid_fkey`: archive
and collection assignment used stale cipher models while organization purge deleted their parents. The converted
cipher coordinators prevent those failures.

Bulk access now uses one outer organization transaction for fresh authorization, all collection/group/direct grant
writes and revisions. A backend-specific trigger rejects the second collection's grant after the first has been
changed; the permanent test verifies both collections and the member revision roll back, then verifies the successful
control. Audit events follow commit. An intermediate-COMMIT mutant makes this test observe the partial first grant
and fail.

Two uninstrumented 35-second STRESS runs on the final production source merged with `762c69b5` completed with zero
deadlocks, 503s, timeouts, panics or BAD responses. Slowest requests were 1,904 and 4,227 ms. Group edits completed
60/42 and group deletions 30/21, versus the base's 793/435 edits and 533/301 deletions in the earlier alternating runs.
Bulk access completed 60/42 batches, all 200. The organization gate and membership fences deliberately serialize
competing authority mutations and editors; their throughput cost remains material even after removing repeated
batch commits. This is explicit local evidence, not proof of an FND-02 capacity objective.

The final instrumented repetition completed without a timeout or 503. Its slowest request was a 6,041 ms group edit:
6,033 ms lay within its controller SQL span, including 4,849 ms for the organization locking query and 1,155 ms for
the membership locking query. The final bulk-access maximum was 5,394 ms with one transaction and a 5,358 ms SQL
span. The instrumented proxy changes scheduling and observes protocol durations, not pure lock durations; even one
SQL command can acquire multiple locks. This explains why a per-lock five-second deadline cannot bound a request.
The deterministic permanent timeout fixture holds an editor fence and runs both member revocation and group
creation: both report the native PostgreSQL lock-timeout cause and exactly HTTP 503,
`{"error":"temporarily_unavailable"}`, `Retry-After: 5`, no-store. Release permits recovery, and no transaction remains
open. The matching Rust capsule verifies `lock_timeout` is 5s inside a transaction, 0 after both commit and rollback,
and 0 on the same backend PID after pool reuse.

### Expanded mutation evidence

The manifest now contains 40 compiled mutants: 38 killed and two surviving redundant checks. The first 18 were
compiled in the original implementation phase; the expanded fence, purge, metadata, cleanup and batch controls
were compiled during this follow-up. Intermediate source-anchor/build problems were corrected and are not counted
as kills. The result artifact retains concrete assertion failures for the expanded cases. Final merged-build results are recorded in the validation table below.

The nested direct-grant lock mutation survives after bulk-access consolidation because that API now holds the
outer organization membership fence throughout. The confirmed-status filter in the shared save helper also
survives: current callers require confirmed status again in `can_edit_any_collection`, `has_custom_permission`,
write-access predicates, or the enclosing collection-bearing coordinator under the same membership fence. Both
defensive checks remain in production. They are reported as survivors with their limited API-level redundancy,
not as kills. The obsolete variant that disabled the old `lock_access` SHARE chain no longer removes the actual
fence; the new editor-CTE and administrative-membership fence mutants each fail held-at-write assertions.

| Mutant | Result | Killing test / assessment |
|---|---|---|
| `ignore-stale-revision` | killed | cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew |
| `second-resolution-conflicts` | killed | cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew |
| `edit-overwrites-count` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `disabled-counted` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `expired-counted` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `deleted-counted` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `stale-counter-increment` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `one-extra-use` | killed | stale_send_models_cannot_lose_counts_or_consume_invalid_sends |
| `ignore-maximum` | killed | Send use is at most once |
| `skip-folder-companion` | killed | compound create and edit |
| `edit-trashed-item` | killed | revocation and deletion fence later edits |
| `bulk-no-transaction` | killed | bulk deletion restoration |
| `skip-favorite-companion` | killed | compound create and edit |
| `skip-attachment-metadata` | killed | compound create and edit |
| `clock-may-regress` | killed | cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew |
| `purge-stale-personal-owner` | killed | DB-06 waiting purges |
| `purge-revoked-owner` | killed | DB-06 waiting purges |
| `editor-membership-fence` | killed | DB-06 held writes fence |
| `admin-membership-fence` | killed | DB-06 held writes fence |
| `org-purge-authority-fence` | killed | DB-06 organization purge keeps |
| `folder-assignment-fence` | killed | DB-06 folder references |
| `bulk-collection-permission` | killed | bulk collection routes |
| `bulk-collection-order` | killed | DB-06 bulk share move |
| `bulk-share-ownership` | killed | DB-06 bulk share requires |
| `attachment-reservation-reload` | killed | DB-06 upload reloads |
| `partial-access-check` | killed | DB-06 partial updates and attachment deletion |
| `attachment-delete-access-check` | killed | DB-06 partial updates and attachment deletion |
| `import-confirmed-membership` | killed | DB-06 waiting saves and empty-item imports |
| `personal-purge-byte-cleanup` | killed | DB-06 personal purge removes |
| `mysql-bulk-org-recipient-prelock` | killed | DB-06 partial updates and attachment deletion |
| `absent-direct-grant-unfenced` | survived | The final bulk-access API outer organization membership fence makes this nested fence mutation redundant on this route. |
| `membership-insertion-parent-gate` | killed | DB-06 a new membership waits |
| `destination-authority-fence` | killed | DB-06 destination collection authority |
| `bulk-share-order` | killed | DB-06 bulk share move |
| `save-confirmed-membership` | survived | Current API paths repeat the confirmed-status requirement in access predicates or the enclosing coordinator while the same membership fence is held. |
| `trash-purge-deadline-recheck` | killed | DB-06 scheduled purges recheck |
| `send-purge-deadline-recheck` | killed | DB-06 scheduled purges recheck |
| `bulk-cleanup-continues` | killed | DB-06 bulk byte cleanup |
| `send-cleanup-emits-delete` | killed | DB-06 bulk byte cleanup |
| `bulk-access-intermediate-commit` | killed | DB-06 bulk collection access updates |


### Final merged-source validation (2027-01-02)

These checks use the production tree after the one merge of main `762c69b5` (DB-03 and BUS-04),
the membership-fence/bulk-access changes and the invalidated-personal-lock existence check. The last bulk-move folder-lock reordering is distinguished below.
Database lanes run sequentially with Apple container, 2 CPU / 2 GiB; binaries and matching Rust test
executables are immutable copies. Regular baselines use exactly `sqlite,mysql,postgresql`, without
`unsafe_test_mode`; file lanes add `s3`, and fault lanes use exactly `postgresql,s3` as CI does.

| Final-source Rust check | Passed unit / integration tests | Ignored opt-in unit tests |
|---|---|---|
| `cargo test --locked --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | 288 / 41 | 18 |
| `cargo test --locked --features sqlite,mysql,postgresql` | 280 / 41 | 18 |
| `cargo test --locked --features sqlite` | 258 / 38 | 3 |
| `cargo test --locked --features mysql` | 206 / 22 | 3 |
| `cargo test --locked --features postgresql` | 224 / 23 | 16 |

All five configurations passed with zero failures. Full-target clippy using the full six-feature set,
formatting, shellcheck and targeted typos passed. The combined standalone-runner, fault-ledger and
object-store-qualification unit command passed all 33 tests. Linux/MSRV toolchains, Linux process-local
TLS trust cases, a real external object store and the opt-in `iam06` suite were not run locally.


| Regular standalone baseline | Passed / skipped | Duration |
|---|---|---|
| Full SQLite, `VW_BASELINE_BUS_SLOW=1 VW_NET01_SLOW=1` | 129 / 48 | 350.7 s |
| Full MariaDB | 129 / 48 | 387.8 s |
| Full MySQL | 129 / 48 | 565.5 s |
| Full PostgreSQL, final production source, `VW_BASELINE_DEADLINE_SECONDS=900` | 345 / 25 | 503.0 s |

These three full runs precede the final PostgreSQL-only invalidated-lock existence probe and the last bulk-move
folder-lock reordering. Before that last reordering, the immutable binary passed all 12 portable DB-06 cases again on each of SQLite, MariaDB and MySQL (35 runner passes,
22 PostgreSQL/feature skips each). An earlier setup attempt used the unsafe-enabled performance binary and correctly
failed the bootstrap-log warning assertion; the full results above use the regular CI feature set. No bootstrap
expectation was weakened. General runner counts include test-file entries with no selected fixture.

The full PostgreSQL run before the last bulk-move reordering passed all 12 portable cases and 21 PostgreSQL DB-06 fixtures, including nested
permission barriers, all-statement interruptions, one-use/count races, exact timeout responses and same-connection
pool reuse. The first regular-feature run exposed the invalidated personal deletion lock returning 503 in the broad
race. The final existence probe restores 400, and both the deterministic negative control and clean full rerun above
verify that fix; the broad expectation remains 200/400. No request deadline or scheduler expectation was changed.


| Additional final-source standalone lane | Result |
|---|---|
| `VW_BASELINE_INNODB_STATEMENT=1 .../run.sh mariadb --test-name-pattern='statement-based binary logging|unplanned revision'` | 26 runner passes, one backend/feature skip, zero failures. |
| Same command on MySQL | 26 runner passes, one backend/feature skip, zero failures. |
| `VW_BASELINE_FILE_STORAGE=s3 .../run.sh sqlite` | Eight passed, one backend-specific skip, zero failures. |
| S3 `.../run.sh mariadb --test-name-pattern='organization purge releases member locks'` | One passed. |
| Same S3 command on MySQL | One passed. |

`.../run.sh` here is `tools/standalone-baseline/run.sh`. Statement and S3 database selections use the unchanged
60-second lane deadline. S3 checks include first-byte-cleanup failure continuing to later objects and all committed
hints/events, Send deletion signaling after cleanup failure, and the successful cleanup control.


| Final fault-lane command (before the last bulk-move lock reordering) | Passed / skipped |
|---|---|
| General `tools/fault-environment/run.sh`, local / loopback S3 | 13 / 0 each; Linux trust-dependent push portions explicitly omitted by the fixture. |
| `node --test tools/fault-environment/iam04.test.mjs` | 2 / 0 |
| `run.sh shared-storage`, local / loopback S3 | 19 / 6; 21 / 4 |
| `run.sh auth-state` | 10 / 0 |
| `run.sh compound` | 1 / 0 |
| `node --test tools/fault-environment/interrupt.test.mjs` | 1 / 0 |
| `node --test tools/fault-environment/bus-03.test.mjs` | 11 / 0 |
| `node --test tools/fault-environment/bus-04.test.mjs` | 19 / 2 |

All ten lane invocations passed with zero failures against the CI-exact PostgreSQL/S3 binary and matching test
executable. The six general-scenario `rollback-observed` records independently prove absent attempted rows,
unchanged revision and zero open replica transactions. A scan of all 63 retained fault log files found no panic.
The ledger continues to treat 503 as client-ambiguous. Real-store qualification and Linux TLS-dependent portions
remain unestablished locally. The final move-only reordering does not change the paths these fault lanes exercise.


The final bulk-move change acquires and authorizes every selected cipher in UUID order before taking the destination
folder's shared reference. A deterministic three-way fixture holds the second cipher query after the first cipher is
owned, starts a single edit of that first item, and deletes the destination folder. Deletion succeeds while both cipher
requests are pending; after release both requests return 400 `Invalid folder`, with unchanged cipher contents and
revisions, no folder links, no open transaction, and a successful new-folder bulk-move control. The recorded SQL
asserts both cipher locks precede the folder reference. The immutable pre-reordering binary fails this same fixture
with folder deletion returning 503 rather than 200. The existing held-write folder-deletion fixture and bulk UUID-order
fixture also pass on the final binary. These two final compatibility/order negative controls are additional to the
40-mutant campaign; fixture-development barrier mistakes are not counted as kills.

All five Rust feature sets in the table above were repeated after this final reordering and passed with the same
counts. Full-target clippy, formatting and targeted typos passed again. No account rotation code changed; the explicit
engine-specific account-lock placement and DB-05 hand-off above are part of the package contract.


The last immutable binary then passed `tools/standalone-baseline/run.sh <backend>
--test-name-pattern='DB-06|^round trips$'` on all four backends: SQLite, MariaDB and MySQL each had 34 runner passes,
23 PostgreSQL/feature skips, zero failures; PostgreSQL had 75 passes, one feature skip, zero failures in 118.2 s.
These final-source selections include all 12 portable cases, all 22 PostgreSQL DB-06 fixtures and the PostgreSQL
round-trip snapshots. They follow the folder-lock reordering; the earlier full baseline and fault counts are not
claimed as full reruns after that last move-only change.

### Main harness reliability merge follow-up

Merged main `48cc9e84` with merge commit `c6144af6`, bringing JOB-03 and the standalone harness reliability changes
into this branch. There were **zero conflicts and zero hand-merged regions**. Git automatically combined
`.github/workflows/fault-environment.yml` and `src/db/mod.rs`. Main's standalone workflow deadlines,
`lib.mjs` server-start/port ownership checks, `mail.mjs` predicate-based hold and the fixture-scoped hold in
`jobs.test.mjs` were retained unchanged; the workflow, library and mail helper are byte-identical to that main.
No DB-06 production source changed in this step, and no test was removed, weakened or moved to an opt-in lane.

Requested merge checks used immutable regular three-backend binaries and matching Rust test executables:

| Check | Result |
|---|---|
| `cargo test --locked --features sqlite,mysql,postgresql` | 285 unit and 41 integration tests passed; 27 opt-in unit tests ignored. |
| `node --test tools/standalone-baseline/checks/*.test.mjs` | 19 passed, including the new server-port checks. |
| DB-06 focused SQLite | 35 runner passes, 23 backend/feature skips, zero failures; 15.8 s. |
| DB-06 focused PostgreSQL | 69 passes, one feature skip, zero failures; 82.7 s. |
| Full SQLite with `VW_BASELINE_BUS_SLOW=1 VW_NET01_SLOW=1 VW_BASELINE_DEADLINE_SECONDS=1080` | 129 passed, 52 backend/feature skips, zero failures; **348.9 s**. |

Focused commands are `tools/standalone-baseline/run.sh <backend> --test-name-pattern=DB-06`.
The full SQLite leg uses **32.3%** of 1080 seconds, leaving **731.1 seconds** of headroom on this local run.
The preceding pushed-head CI attempt reached its old 480-second deadline without a test assertion failure; that
censored result cannot establish a completed CI duration. The local result is not a guarantee for a slower runner.

All 12 portable DB-06 cases together consumed **14.1 seconds (4.0%)** of this full leg. Its three largest fixtures were
existing slow socket checks: BUS-01 ping/close **45.8 s**, NET-01 silent anonymous close **45.4 s**, and BUS-02 write
deadline **30.9 s** (122.1 s combined). Other larger fixtures included mail retry (13.0 s), emergency-access deadlines
(12.0 s) and OIDC dependency failures (10.5 s). The earlier local DB-06 full SQLite run took 350.7 s; this merge run
is similar. There is no matched pre-package timing here that supports attributing a doubled SQLite leg to DB-06.
These totals also do not isolate the cost of changed transaction behavior inside older fixtures.

The portable atomicity, interruption, access/deletion, conflict and Send-count cases are required correctness coverage
and should remain mandatory. The PostgreSQL-only 1,000/5,000-member timing dimensions could be separated into a
performance lane while retaining a smaller mandatory authority/insertion-fence race; they are already skipped on
SQLite and moving them would not help this leg. No such rearrangement was made. Existing slow fixtures remain
explicitly enabled in this full run, preserving CI coverage.


### Administrative provisioning and actor-scope review corrections

The current PostgreSQL gate is `FOR NO KEY UPDATE` in all four administrative scope arms. Administrative
membership insertion explicitly takes that gate; a child foreign-key `KEY SHARE` remains compatible. This removes
the cycle in which an administrator held the organization `FOR UPDATE` while an editor held its membership and
needed the organization's foreign-key reference. Collection/grant changes, member edits, My Items provisioning,
and V2 member upgrades use the same administrative organization/membership order. V2 input is sorted by membership
UUID before loading and writing members. Second-factor removal locks all of the account's existing memberships,
then the account at `FOR NO KEY UPDATE`, before applying factor removal and possible policy revocations. MySQL's
account prelock and SQLite's writer transaction remain unchanged.

Ordinary organization item creation, sharing, and organization import use `OrganizationActor`: PostgreSQL fences
only that actor's existing memberships in membership UUID order before object locks. It neither locks the
organization parent nor scans or locks other actors' membership rows. This includes the actor's source and
destination organizations during sharing. InnoDB still resolves the complete revision-recipient scope before its
ordered user prelock; this new scope does not weaken that backend's account/FK protection.

Confirmation, demotion, restoration, and first Personal Ownership policy enablement now commit their parent state
and required My Items collections/grants in the same organization transaction. A provisioning error rolls back the
parent state and all grants; no committed confirmation hint is sent for that failure. Confirmation mail retains its
previous delivery-before-row-write behavior outside the transaction. With mail enabled, a preflight checks the
accepted membership and policy, sends mail, then repeats the membership and policy checks under the transaction's
fence. Mail delivery can therefore precede a subsequent database failure; it is not a commit acknowledgement.
Collection provisioning does not retry a deadlock inside an already-open outer transaction, and preserves its typed
last error so IAM-04 can return the exact temporary-unavailability response.

For a mixed batch initially planned as entirely personal, a later selected item can move to an organization before
its row lock is acquired. The batch then rolls back with the exact HTTP 503 contract, including `Retry-After: 5`
and no-store. The server does not grow its membership lock set after owning an earlier cipher. A fresh request
recomputes the plan; ordinary inaccessible shared items retain their permission/resync refusal.

The personal-purge folder ordering hand-off remains: folder deletion is inside the all-or-nothing transaction,
but the existing folder loading/deletion helper does not acquire the complete set in one ordered locking query.
Two concurrent folder-only purges are exercised; that observed outcome does not establish a global folder-order
contract. Adding an ordered set-lock helper is a separate follow-up, rather than changing the existing shared helper
as part of this correction.

Merged `origin/main` at `889185f6` using merge commit `1221386c`, with zero conflicts or hand-merged regions.
DB-07's deployment-only writer verification, checkout caps, idle retirement and TCP defaults were retained.
The diff of this merge in `src/db/mod.rs` leaves `RevisionScope`, authority preparation, and the transaction-local
`SET LOCAL lock_timeout` statement unchanged. Performance comparisons below use immutable pre-merge executables
and one frozen harness; final compile/baseline checks use the merged source.


### Bounded long-coordinator diagnosis

This phase is diagnostic. The overload regression was subsequently accepted for this package with the follow-up
below; no narrowing of production locks was implemented. Comparisons use the immutable pre-DB-07 executable built from the reviewed
corrections at `af81908d`, with temporary PID, static route and native-thread diagnostic tags. The application
runs on the macOS host (15 Rocket workers, blocking maximum 512); only PostgreSQL has a two-CPU container limit.
The frozen mixed workload uses pool 24, 1,000 additional confirmed members, 256 accepted members and five real
members (1,261 memberships initially), policies 3/5 and My Items. Each replay observes 35 seconds. One loop is
removed per replay; all other jobs are retained. The four requested replays were run once each, with no retries.

| Removed loop | Requests | Lock-timeout HTTP 503 | Typed ownership-plan HTTP 503 | Weighted host CPU busy |
| --- | ---: | ---: | ---: | ---: |
| Organization purge, replay 1 | 20,316 | 0 | 0 | 50.9% |
| Organization purge, replay 2 | 19,594 | 0 | 1 | 58.8% |
| Organization import, replay 1 | 21,314 | 0 | 1 | 53.9% |
| Organization import, replay 2 | 19,941 | 0 | 2 | 53.0% |

There were no pool-checkout failures or database error-message records in these four replays. The four 503s
are independently witnessed ownership-plan invalidations in personal purge, taking 132–157 ms, with the exact
temporary-unavailability response. They are not lock timeouts. Successful ordinary member edits numbered
2,169 / 2,315 without organization purge (p50 29 / 31 ms, maximum 248 / 216 ms), and 1,487 / 1,816 without
organization import (p50 34 / 41 ms, maximum 161 / 368 ms). With purge removed, import had 699 / 494 successes
(p50 48 / 69 ms; maximum 134 / 190 ms). With import removed, purge had seven successes in each replay
(p50 1,156 / 1,014 ms; maximum 1,736 / 1,281 ms).

Both removals eliminate the observed lock-timeout convoy in this bounded sample. This is not a causal separation:
these hosts were substantially quieter than the stalled full-workload hunt runs (about 98–100% busy). Full-workload
head runs also sometimes completed without lock timeouts. The earlier bounded hunt had convoys in five of eight
head replays: 72,361 requests, 49 typed lock-timeout 503s and four ownership-plan 503s; four interleaved base replays
had 57,943 requests and no 503. Shared host pressure can amplify the lock convoy, but these results do not prove
it is the sole cause. Removing import also prevents accumulated imported items from lengthening later purges.
No further replay was run after the four-replay bound.

### Long coordinator lock inventory and unimplemented options

The following describes PostgreSQL application row locks. Ordinary INSERT/UPDATE/DELETE tuple locks and
foreign-key `KEY SHARE` references apply in addition. All locks last until the enclosing transaction commits or
rolls back; a five-second `lock_timeout` limits each acquisition wait, not the transaction's total duration.
Nested `DbConn::transaction` calls reuse the outer coordinator and do not acquire another scope.

| Coordinator | Explicit locks and writes | Invariant and duration |
| --- | --- | --- |
| Organization purge (`Cipher::purge_organization`) | Organization `FOR NO KEY UPDATE`; every existing organization membership `FOR NO KEY UPDATE` in membership UUID order; every selected cipher `FOR UPDATE` in cipher UUID order before deletion; deleted cipher children/attachments, then cipher DELETE; selected revision recipients' users `FOR NO KEY UPDATE` in UUID order, then revision UPDATE, last | Gate excludes administration and new membership insertion. Membership fences prevent concurrent editors/creators and authority changes. Cipher locks freeze edits, sharing, links and deletion; reload prevents resurrection. My Items classification follows cipher locks. The quiet 3,000-item purge previously measured 6.614 s; a loaded full-workload replay reached 7.891 s. Object deletion runs after commit. |
| Organization import (`post_org_import`) | No organization gate and no all-member sweep. Only the actor's existing memberships `FOR NO KEY UPDATE`, UUID ordered; fresh membership read; inserted collections, optional Manage grants, folders, ciphers and companions; assigned folder references `FOR SHARE`; revision users last | Actor fences stabilize confirmed membership and collection/grant authority against administrators and factor-policy revocation. `Collection::lock` and `Membership::lock_by_user_and_org` are plain reads here; their protection comes from the coordinator fence, not additional collection/member locking SQL. Inserted-row locks grow with import size. A long importer can hold its membership while an administrator waits for it after obtaining the gate and some earlier memberships, propagating a convoy. Earlier isolated 3,000-item import measured 5.405 s with no member-edit 503; loaded replays also hit a 15 s client deadline, which does not establish whether the transaction later committed. In the reviewer's single 1 ms debug-build cell, a 1,000-item import took 12.8 s; one group edit timed out with 503 after 5 s and some members waited up to 5 s, against about 100 ms for base administration. |
| Bulk collection assignment (both aliases) | Organization actor scope: only actor memberships, UUID ordered, on PostgreSQL; sorted selected ciphers `FOR UPDATE`; destination collection validation is a plain read; links changed under their cipher parent; revisions last. MySQL/MariaDB still prelock all organization recipient accounts; SQLite takes its writer transaction | Whole-batch authorization and links are atomic. Work grows with selected ciphers and assignments. Actor fences freeze destination authority because administrators must fence that membership; cipher locks serialize item-side assignment and deletion. Other PostgreSQL actors can write unrelated items during the batch. Same-actor writes, selected items and administration still contend. |
| Collection deletion | Collection scope obtains the organization gate and all memberships; DELETE of matching cipher-collection links, direct/group grants and collection; users last | It does not lock each affected cipher first. The broad membership fence is what drains editors and freezes their authority before link removal. Dropping this fence alone would invalidate that protection. Work grows with link/grant count. Bulk collection deletion invokes these transactions separately. |
| Bulk share, trash, restore, archive, hard delete and move | Actor memberships when shared items are involved, then selected cipher parents in UUID order; child writes; folder references after ciphers; users last. Bulk share uses actor scope. No organization gate/all-member sweep | Selected-item contention is inherent to all-or-nothing batch semantics. Ordinary edits of other ciphers need not wait on those cipher locks, although same-actor membership fences still conflict. No extra broad administrative lock is needed merely to count revisions. |
| Personal import/purge and folder deletion | Personal import writes new rows in one user scope. Personal purge locks selected cipher parents, deletes children and folders, then users last. Folder delete locks its folder and removes its links. No organization gate | Size-dependent transactions remain atomic. The previously recorded personal-purge ordered-folder-set follow-up remains open; this phase makes no new folder-order claim. |

For purge, the all-member fence is not intrinsically needed for final revision accounting: recipients are already
queued and written in the final DB-04 users-last phase. Holding the organization gate excludes administrative
membership, grant, policy and My Items provisioning changes. Holding the actor's own membership prevents its
owner authorization from being revoked by paths such as factor-policy enforcement. Each selected cipher's row
lock plus fresh reload can serialize edits/deletions and its link changes. Other members' independent authority
changes advance their own revisions; exact snapshot-recipient behavior still needs races before changing scope.

However, narrowing the scope alone is incorrect. `CollectionCipher::delete_all_shared_by_organization` currently
deletes every link into an ordinary shared collection in the organization, without filtering cipher IDs. With
ordinary creators allowed to proceed, a new post-selection cipher can commit with links and survive the purge's
selected-cipher deletion, but then lose those links to the global cleanup. A concurrent personal-to-organization
share has the same issue. The cleanup must be restricted to the locked, protected My Items ciphers from the purge's
selection; new unselected items must survive with their companions. This is an invariant requirement for the
proposed change, not a failure observed under the current all-member fence.

Unimplemented options, in increasing scope:

- Keep the current fences: no new correctness gap, but known organization-wide throughput regression and long
  administrative waits remain. Increasing timeout or retrying would not remove that blocking and was not done.
- Give purge a dedicated scope: gate plus actor's membership, retaining authority-org bookkeeping, existing sorted
  cipher locks and final users-last revisions; also restrict shared-link cleanup to the selected protected cipher
  IDs (respect backend bind limits). Keep MySQL's whole-recipient user prelock and SQLite's writer transaction.
  This permits unaffected creates/edits while preserving an atomic selection cutoff. Selected item edits and other
  administrators still wait, and large purges still hold many cipher locks. Required proof: post-selection create
  and share keep links; selected-item edits/deletes cannot resurrect rows; My Items stay protected; owner revocation,
  revision recipients and the exact 503 contract remain correct. Reusing membership scope directly is insufficient:
  its PostgreSQL authority-org bookkeeping and MySQL recipient scope are different.
- Give collection deletion an affected-cipher locking plan before its link deletion can run concurrently with editors.
  Bulk collection assignment now uses actor authority fencing with its existing sorted cipher locks; unlike purge,
  its link writes already have selected parents. This implemented change does not justify narrowing collection deletion.
- Remove redundant nested per-grant membership locks under the administrative gate without weakening lower-level
  callers. They cost a round trip per user: the reviewer's single 1 ms debug-build collection edit with 1,000 users
  took 4.9 s on head against 3.4 s on base. Keep ordering and interruption proof when consolidating those queries.
- Investigate the MySQL/MariaDB member-edit account prelock: it now locks every account in the organization to
  preserve users-first ordering. Measure the resulting scope and design any narrowing together with revision accounting.
- Reduce purge/import statement count with set-based database work while retaining one commit. This can reduce hold
  time but costs a larger model refactor: preserve My Items, audience accounting, bind limits, attachment-byte
  cleanup and every backend's failure behavior. It does not itself remove a broad membership fence.

Removing import's actor fence would reopen access-revocation races; releasing it before commit is not a smaller
safe change. Splitting purge/import into batch commits violates their current atomicity requirement. Actor-first
reordering of an administrative all-membership sweep would conflict with the binding membership UUID order;
no such exception was introduced. Bulk assignment actor scope is the only narrowing implemented in this round;
the purge, collection-deletion and set-based options remain follow-up work.

Final merged-source compilation passed all five feature configurations: main tests 297 passed/34 ignored for
`sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode`, 289/34 for all three engines, 260/3 for SQLite,
208/3 for MySQL and 233/32 for PostgreSQL. Every configuration also passed its additional integration suites;
Clippy and executable build passed. Four focused new PostgreSQL coordinator cases (36 runner passes including
subtests) passed. At the diagnostic stop, the final full baseline continuation was interrupted and the new reviewer/own mutation
reruns had not executed. The completion phase below supersedes that incomplete state. Historical tests and mutants
above describe their original heads and are not relabelled as merged-head runs.


### Merged-head completion after the overload ruling

The campaign accepted the overload behavior above and retained the current fences. No narrowing or load replay
followed that decision. The frozen executable includes merge `1221386c`; later source changes only clarify the
administrator/editor wait comment, make the bulk-collection order mutant deterministic (descending sort instead
of reversing arbitrary HashSet iteration), and make the mixed-item race fixture deterministic by sharing the later
of two newly created items. Baseline runner checks passed 19/19; formatting, targeted typos and diff
checks passed.

| Completion command | Passed | Skipped | Failed | Duration |
| --- | ---: | ---: | ---: | ---: |
| `tools/standalone-baseline/run.sh sqlite` | 130 | 68 | 0 | 388.9 s |
| `tools/standalone-baseline/run.sh postgresql` | 376 | 23 | 0 | 608.9 s |
| `tools/standalone-baseline/run.sh mysql --test-name-pattern='DB-06|DB-04|revision'` | 42 | 42 | 0 | 47.2 s |
| `tools/fault-environment/run.sh compound` | 1 | 0 | 0 | 4.5 s |

The full baseline runs enabled `VW_BASELINE_BUS_SLOW=1` and `VW_NET01_SLOW=1`, used the immutable matching
application/test executables, Apple runtime and one two-CPU database at a time. Skips identify backend, opt-in
storage, preceding-binary, statement-mode, pooler or Linux trust prerequisites; they are not successful coverage.
This phase did not run `iam06`, a real external object store or a real client profile. Historical broader storage
and MariaDB results above remain tied to their original heads.


The own-source mutation rerun used the existing 40 definition/test entries on the DB-07 merged source, with the
full six-feature profile. Compilation and execution were separated so builds could run while the independent
review database matrix was active; execution remained one matrix at a time. Every staged executable was checked
against its recorded SHA-256 immediately before its killing test. The two named model-unit controls passed before
unit-mutant execution. All 40 entries compiled; 38 were killed by their tests and two survived: the nested direct-grant
fence is covered by the outer organization fence on the tested route, and confirmed status is repeated in access
predicates or the enclosing coordinator. Neither guard was removed from production. The administrative-membership
fence and organization-purge authority entries apply the same source change and share an executable hash; they use
different killing tests. There are 39 distinct variants (37 killed, two survivors), exceeding the required 15.
The machine-readable results retain the killing tests, failure evidence and executable hashes.


The reviewer rerun covered every `^DB-06` test for 20 conditional variants, plus the cross-organization assignment
variant on SQLite and MySQL. The corrected control passed 95 runner tests, one feature skip and zero failures.
Final PostgreSQL outcomes were 15 killed and five survivors. Cross-organization assignment survives PostgreSQL's
independent authority guard but is killed on both SQLite and MySQL. Across tested backends, 16 of the 20 variants
are killed; four remain survivors. All ten originally identified material survivors are now killed on at least one
relevant backend. Full details, killing tests and survivor assessments are in
[`review-mutation-results.json`](evidence/DB-06/review-mutation-results.json).

The remaining survivors remove a nested grant-save fence, a nested grant-delete fence, the targeted Membership
scope fence, or the purge's repeated organization predicate. Enclosing authority fences or the independently
checked organization protect the tested PostgreSQL paths. This does not establish that lower-level helper guards
are unnecessary for other callers or backends; all production guards remain. The own-source two survivors are
similarly retained as defense in depth.

The rerun also corrected proof quality. The mixed-item fixture now creates two items, sorts their IDs and shares
the later item, instead of relying on 64 random attempts to find an earlier ID. Its previous unrelated setup failure
is not credited as mutation proof. The member-edit race pauses on the actual grant INSERT rather than on an optional
nested lock query, so removing that query cannot produce an artificial barrier-missing kill. Required ascending
membership UUID order and membership-before-data-write assertions now catch descending administration and an
unordered editor fence. The isolated Rust test process initially cleared the conditional mutation selector;
only the temporary mutation executable forwards that selector to its child. The resulting session-timeout mutant
is killed by the existing commit/rollback/pool-reuse test. No selector or temporary instrumentation enters production.
Superseded observations and the corrected outcomes are distinguished in the result artifact.


### CFG-05 integration on current main

Merged `origin/main` at `4d3c647f` as `5e57140f`, with zero conflicts and no manual merge regions. The revision-scope
and pool-type prefix is byte-identical to `85f19acb`; the entire transaction/authority tail starting at
`begin_transaction_stmt` is also byte-identical. The incoming database-module changes concern bootstrap admission,
query-logger installation and capability declarations. No revision, authority or row-lock path changed in this merge.
The original mutation and all-backend evidence remains tied to its DB-07 source; it was not relabelled or rerun as a
CFG-05 measurement. No further load replay was made.

As requested for this clean merge, all five feature unit/integration configurations, all-target Clippy with warnings
denied, and the regular three-engine executable build were repeated. Every configuration passed:

| Features | Main unit passed / ignored | Additional integration passed | Failures |
| --- | ---: | ---: | ---: |
| SQLite, MySQL, PostgreSQL, mimalloc, S3, unsafe test mode | 306 / 38 | 52 | 0 |
| SQLite, MySQL, PostgreSQL | 298 / 38 | 52 | 0 |
| SQLite | 265 / 3 | 40 | 0 |
| MySQL | 213 / 3 | 24 | 0 |
| PostgreSQL | 240 / 36 | 34 | 0 |

Additional suites are `availability_api`, `database_bootstrap`, `managed_startup`, and `provider_startup`.
Managed startup contributes nine cases on PostgreSQL-enabled configurations and is inapplicable to the others.
Ignored Rust tests retain their fixture prerequisites; this table does not count them as passes. The final full
PostgreSQL baseline uses fresh immutable executable copies from this merged source, with the matching test binary.


The final complete PostgreSQL baseline on `5e57140f` passed **376 runner tests, 23 skips, zero failures** in
596.6 seconds, including every DB-06 case, the corrected race/order assertions, forced contention/deadlock mapping,
and the existing slow network fixtures. No source fix or additional test retry was needed after the clean merge.
The retained final counts and executable hashes are in [`validation.json`](evidence/DB-06/validation.json).
The earlier full SQLite, MySQL subset, compound and mutation results remain the explicitly approved pre-CFG phase;
they were not repeated after this unchanged-transaction integration.


### Third review: bulk assignment scope and independent confirmation guards

The production delta from `321d0de4` changes bulk collection assignment to `OrganizationActor`, reusing the scope
already used by organization import. Sorted cipher locks and transaction-local permission checks are unchanged.
A held batch permits another member to edit a different cipher; a destination grant revocation waits for its actor
fence and the next assignment is denied after revocation commits. A multi-organization actor fixture pins ascending
membership UUID order, and the sharing fixture now also covers bulk share's absence of an administrative gate.

Confirmation has separate status and policy recheck fixtures with mail disabled. Each pauses before BEGIN, commits
a conflicting state change, then requires a 400 without changing the membership or key. The policy fixture changes
only the policy row: using the policy API also revokes accepted members, which would mask a missing policy check.
The BUS-04 document now reflects the existing atomic provisioning test: a refused My Items collection leaves the
member accepted and announces no confirmation.

Merged `origin/main` at `3d2fc2b8` as `4f6eb062`, with no conflicts. Built the three-engine application and matching
test executable with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4`. Commands, hashes and mutation assertion evidence
are in [`review-round3.json`](evidence/DB-06/review-round3.json). All counts below are Node runner counts including
subtests and file entries; an empty file entry is not additional behavioral coverage.

| Command / variant | Passed | Skipped | Failed |
|---|---:|---:|---:|
| `run.sh postgresql --test-name-pattern=^DB-06` | 100 | 1 | 0 |
| `run.sh mysql --test-name-pattern=^DB-06` | 36 | 43 | 0 |
| `run.sh sqlite --test-name-pattern=^DB-06` | 36 | 43 | 0 |
| Instrumented positive control, only the new/extended fixtures | 34 | 0 | 0 |

The backend skips are PostgreSQL-proxy fixtures on other engines and the opt-in SQLite/S3 byte-cleanup fixture.
The regular application/test build and syntax, formatting and spelling checks passed. CI owns the full feature
matrix and full baselines this round; they were not repeated locally. MariaDB and broader fault/object-store
campaigns were not rerun for this one-line scope change. Earlier evidence remains tied to its named source.

The unchanged reviewer B7 cell was reused once before and once after the fix, with `LARGE_RTT=1 LARGE_SIZE=1000
LARGE_WRITERS=6 LARGE_ONLY='bulk assignment, 500 items'`, a two-CPU / 2 GiB PostgreSQL container and immutable
three-engine debug executables. This is a bounded reproduction, not a capacity guarantee:

| Observation | Before (`321d0de4`) | Actor scope |
|---|---:|---:|
| Assignment status / duration | 200 / 5,328 ms | 200 / 5,606 ms |
| Member writes during assignment, success / 503 | 6 / 5 | 125 / 0 |
| Member write p50 / maximum | 5,014 / 5,097 ms | 74 / 163 ms |
| Other user's folder reads, success / maximum | 88 / 20 ms | 92 / 59 ms |
| Host CPU busy / database throttling | 20% / 0 ms | 33% / 0 ms |

Five temporary conditional variants compiled together; the selector was forwarded only by the exported test harness.
Its unselected control passed all new/extended fixtures. Each executable hash was checked before execution. All five
variants were killed by intended assertions, rather than setup, compilation or missing-barrier failures:

| Mutant | Killing fixture / observed failure |
|---|---|
| Remove transaction-local confirmation status recheck | `confirmation rechecks status`: confirmation returns 200 instead of 400 after revocation |
| Remove transaction-local confirmation policy recheck | `confirmation rechecks policy`: confirmation returns 200 instead of 400 with 2FA required |
| Restore broad bulk-assignment scope | `bulk assignment permits an unrelated member write while held`: that member gets 503 instead of 200 |
| Restore broad bulk-share scope | `sharing and import …`, bulk-sharing subtest: SQL acquires the organization gate |
| Reverse actor membership fence order | `item creation uses only actor memberships …`: SQL contains descending UUID order for a real two-organization actor |

No mutation selector or instrumentation enters production. Other minor/redundant survivors retain their guards;
this bounded round does not reopen the earlier mutation campaign. Purge narrowing, collection-deletion planning,
redundant per-grant round trips and MySQL/MariaDB recipient-prelock scope remain documented follow-ups.


#### JOB-04 integration before the single push

Current main moved to `c9611c96` (JOB-04); merged as `83b5a893`. Only `src/api/core/sends.rs` conflicted, in the
scheduled purge loop. The resolution retains DB-06's cutoff and locked `delete_if_due` recheck, row-first deletion
and post-commit byte cleanup. It adds JOB-04's `may_continue` before each item and `conn.leased` around the deletion
audit event. The row transaction inherits JOB-04's lease validation after BEGIN and before commit. Committed
row deletion still proceeds to byte cleanup outside SQL; process death there can leave bytes without a row.
The two stale JOB-04 statements about file-first Send deletion now describe this row-first outcome. Other overlapping
files merged automatically; no authority scope or lock-order resolution was needed in `src/db/mod.rs`.

The three-engine application and matching test executable compiled on this merge. The MySQL/SQLite subsets, B7
reproduction and five narrow mutants above remain attributed to their pre-JOB-04 sources; only the PostgreSQL
DB-06 subset was repeated after this merge, as requested. Full baselines and feature matrices remain with CI.

The post-JOB-04 PostgreSQL rerun passed **100**, skipped **1** (SQLite/S3 cleanup prerequisite), failed **0**,
in 117.6 seconds. Application and matching test executable hashes are retained in the round-three evidence.


### JOB-04 handler timeout expectation correction

CI on `28121268` exposed a stale JOB-04 test expectation: a leased handler transaction expected no lock timeout,
but DB-06 sets `SET LOCAL lock_timeout = '5s'` before JOB-04 adds its ten-second idle timeout. Production behavior
is unchanged. The assertion now requires `t 5s 10s 1`; both commit and rollback still require the pooled session to
return to `f 0 0 0`. The job store's separate Diesel transactions retain their ten-second lock timeout, including
recovery; takeover does not depend on an unlimited handler lock wait. The JOB-04 timing and limits text now agrees.

Built application/test executables with CI's `--features postgresql,s3`, four build jobs and debug info disabled.
Ran the entire PostgreSQL provider-contract step on macOS / Apple containers, sequentially, with two CPU / 2 GiB:
`VW_BASELINE_TEST_BIN=<postgresql,s3-test-bin> node --test --test-concurrency=1
 tools/fault-environment/bus-03.test.mjs tools/fault-environment/job-03.test.mjs tools/fault-environment/job-04.test.mjs`.
Result: **29 runner passes, zero skips/failures** in 100.3 s, including the JOB-03 store contract, all 20 JOB-04 lease
contract tests, real-handler audit and takeover tests. Platform-specific Linux push behavior remains with CI.

The first `^DB-06` PostgreSQL run passed 99, skipped one, but could not find the pool-reuse Rust capsule in the
PostgreSQL-only test executable: that capsule is gated by both SQLite and PostgreSQL. Rebuilt only the capsule
carrier with `sqlite,postgresql,s3` and repeated the full `run.sh postgresql --test-name-pattern=^DB-06` command
against the unchanged PostgreSQL application. Result: **100 passed, one cleanup prerequisite skip, zero failures**
in 119.4 s, including the commit/rollback/pool-reuse capsule. Formatting, spelling and diff checks passed.
