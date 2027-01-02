# DB-06 Protect compound vault mutations

DB-06 extends DB-04's `DbConn::transaction` and `RevisionScope`. SQL companions and revisions commit together;
external events, notifications and object operations follow the outer commit. No schema or dependency changes.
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
| Organization import | One transaction; membership taken from an earlier request guard | Reload and hold confirmed membership in the transaction. Lock existing destination collections and grants before recomputing import, Manage and collection-creation authority. |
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

PostgreSQL acquires authority fences before object locks. The global order is organization parent rows (administrative
operations only), membership rows in membership UUID order, ciphers in cipher UUID order, then folders and child rows.
Ordinary organization edits take `FOR NO KEY UPDATE` on all of the actor's existing memberships before the first
cipher lock; the dependent CTE completes those fences before locking the cipher. Bulk plans inspect all requested
cipher IDs before choosing the personal fast path. Personal-only edits query and lock only `ciphers`, with the same
number of database round trips as before this fence change. If a transfer invalidates a selected personal row before
its lock is obtained, the request rolls back with the exact temporary 503 response and can resync.

Organization/collection/group administration first locks organization parent rows with `FOR UPDATE`, then all
memberships of those organizations with `FOR NO KEY UPDATE`. This intentionally costs O(organization members): it
fences deleted and changed grants and groups without locking each grant chain. The parent gate also conflicts with
the foreign-key lock required to insert a new membership, closing the absent-membership gap. Targeted membership
operations take that organization gate and the target membership. Direct grant insertion/removal independently
fences its target membership before changing a grant. Editors never lock the organization parent. Row ordering is
independent of revision recipients, which remain deduplicated and ordered by user UUID.

Reads after waiting see current committed rows at READ COMMITTED. A revocation/deletion that commits first is
observed and denied. A mutation already holding its authority fence commits before conflicting revocation can
commit; the next mutation is denied. Hard deletion cannot be undone by an old model. Full content edits refuse a
trashed item after checking access; favorite/folder partial edits, moves, sharing and attachment operations retain
their existing support for trashed items. Scheduled trash/Send purges lock and reload the listed row and recheck
its current deadline, so an intervening restore or expiry extension survives.

SQLite retains DB-04's `BEGIN IMMEDIATE` writer lock. InnoDB retains its ordered user-scope prelock before the first
mutation read. `RevisionScope::Ciphers` resolves the union of owners, organization members and actor for mixed-item
batches rather than extending the lock set item by item. PostgreSQL transactions batch `BEGIN` and
`SET LOCAL lock_timeout = '5s'` in one round trip. The setting expires at commit/rollback, including pooled reuse.
This is a per-lock acquisition deadline, not a statement or HTTP deadline. A request may wait for several distinct
locks and make many transactions (the pre-existing bulk-access route updates each collection and assignment
separately). `DbPool::get` also has a configured `DATABASE_TIMEOUT` for waiting on its permit and for native pool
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
* SQL outages and transient contention at these shared transaction boundaries return the IAM-04 503 shape instead
  of a misleading 400. SQLite's unknown storage errors retain IAM-04's conservative temporary classification.
* File Send cleanup failure is reported after its SQL deletion, rather than ignored. A rollback preserves its bytes.
* Ordinary success payloads, notification types, Send token lifetimes and database selection are unchanged. No public
  provider selector, migration, new dependency or protected configuration file was introduced.

No migration is needed. The contention contract requires every active writer to run this package; an older writer
can still check a stale model before its write and overwrite a newer edit. Rollback restores that earlier behavior.
An older binary can also replace a future logical cipher date with wall time, causing clients holding the newer date
to ignore older item hints until full sync. Inspect the skew warning before rollback and account for client resync;
there is no automatic data repair or timestamp rewrite on upgrade or downgrade.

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

### Commands and results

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

### Query and concurrency observations

The committed round-trip snapshots retain one commit per SQL mutation. Personal create/edit/folder/favorite totals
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

### Deliberate mutation tests

`python3 tools/standalone-baseline/compound-mutants.py` applies, builds and tests one changed production source at a
time, restores exact source bytes and rebuilds production afterwards. MySQL/PostgreSQL client library build settings
above are needed on this machine. Eighteen compiled mutants were written and killed; zero survivors. Initial
compile-only failures were corrected and rerun and are not counted as kills. The mutant campaign predates only the final import destination lock; its killing tests were rerun positively in
the final feature and focused suites. Machine-readable results are in
[`compound-mutants.results.json`](../../tools/standalone-baseline/compound-mutants.results.json).

| Mutant | Killing test |
|---|---|
| `ignore-stale-revision` | `cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew` |
| `second-resolution-conflicts` | `cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew` |
| `clock-may-regress` | `cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew` |
| `edit-overwrites-count` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `disabled-counted` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `expired-counted` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `deleted-counted` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `stale-counter-increment` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `one-extra-use` | `stale_send_models_cannot_lose_counts_or_consume_invalid_sends` |
| `ignore-maximum` | `Send use is at most once` |
| `skip-folder-companion` | `compound create and edit` |
| `edit-trashed-item` | `revocation and deletion fence later edits` |
| `bulk-no-transaction` | `bulk deletion restoration` |
| `skip-favorite-companion` | `compound create and edit` |
| `skip-attachment-metadata` | `compound create and edit` |
| `absent-direct-grant-unfenced` | `an absent direct grant cannot revoke a group edit past its authorization` |
| `purge-stale-personal-owner` | `waiting purges use current ownership and owner authority` |
| `purge-revoked-owner` | `waiting purges use current ownership and owner authority` |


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

Follow-up local checks used the same production binary (the only Rust addition is a mapper test):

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

Reviewer scripts were copied unchanged and run against standalone debug binaries with identical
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

Every phase completed with zero deadlocks, request timeouts or 503s. The administrative writer drained in both fixed
runs; this does not establish identical throughput to base. The mixed workload completed with zero deadlocks on
both base runs and both fixed runs, and zero 503s on fixed. Fixed group deletion completed 20 and 13 requests (all
200), group edits 40 and 26 (all 200); the slowest requests were 8,710 and 13,019 ms. Base completed 793/435 group edits and 533/301 group deletions in the corresponding runs, all 200,
versus fixed 40/26 edits and 20/13 deletions. Each broad authority mutation serializes on the organization gate and
its membership fence, so closed owner loops make far fewer round trips through competing multi-transaction grant
updates. Base recorded eight database-message 400s in each run (collection assignment: `Error adding cipher to collection`;
bulk archive: `Error saving archive`). Fixed had zero such responses, panics or
other BAD results. Serialization and all-or-nothing boundaries have a material throughput cost under this extreme
18-loop mixed workload. These small local runs establish absence of the observed starvation/deadlock regression,
not a capacity objective or a production latency guarantee.

With one response-delay proxy, six human-paced editors and one group writer, at 10/20/40 ms database RTT, base group
p50 was 872/1,386/2,312 ms; fixed was 876/1,681/2,841 ms. Both completed all phases without failures. The earlier
review's uncoordinated single-run measurement of shared edits was 38 versus 27 RPCs and local medians about
18/13.6 versus 10.9/12.5 ms; it remains a historical observation, not a new benchmark. Current proxy snapshots record
the final statement sequences; personal edits explicitly assert 19 warm round trips and no membership lock.

The permanent large-organization fixture inserts synthetic memberships to exactly 1,000 and 5,000 rows. Group-change
fences lock one organization row and exactly those membership rows. Seven requests measured p50/max of 30.3/34.7 ms
at 1,000 and 105.0/135.5 ms at 5,000 on this host. In both cases an editor arriving while the administrative write was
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
| `DELETE /organizations/<org>/users`; `PUT .../users/revoke`; `PUT .../users/restore`; `POST .../users/confirm`; `POST .../users/reinvite` | Up to N membership-save/delete organization transactions | These routes deliberately return per-member error results. Confirmation/restoration may additionally provision My Items in a separate user-scope transaction, not another organization gate. Mail reinvites can perform no membership write. |
| `PUT /organizations/<org>/policies/<type>` activating Single Organization / Two Factor policy | E membership-save organization gates during enforcement; policy save is separate SQL | A later enforcement failure can leave earlier members revoked. Policy/default-collection provisioning also has a separate boundary. This is a policy/account lifecycle follow-up. |

The two bulk deletion routes log their `CollectionDeleted` / `GroupDeleted` audit events **before** the individual
model deletion transaction. A SQL failure can therefore leave an event for an undeleted object; retrying only the
remaining IDs can duplicate that event. An event-store failure is logged and does not prevent deletion, so a
successful deletion can also lack its event. An identical retry stops at a missing object before generating another
event for that object and cannot repair a lost event. Neither route issues an explicit notification call; model user
revision changes commit per deletion. The follow-up must choose an atomic batch or explicit per-item results,
reconcile retry semantics, and move audit events after the relevant commit. This package leaves those routes unchanged.
