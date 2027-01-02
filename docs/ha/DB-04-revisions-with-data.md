# DB-04 Commit revisions with their data

DB-04 closes hazards 7 and 8 in [DB-01](DB-01-consistency-boundaries.md). Each SQL mutation commits its affected
users' revision dates in the same transaction. An error writing a revision rolls the data back. Losing the commit
response can leave the whole change committed.

| Operation | Transaction boundary |
|---|---|
| Cipher create and edit | Cipher, attachment metadata, folder, favorite and archive writes. The acting user's metadata and the cipher's vault audience contribute to one revision batch. |
| Share, import and collection assignment | Use the existing transaction for each share, each import and each collection-assignment request. Queue the users gaining or losing visibility, including direct and group grants and My Items owners. |
| Move and partial edit | Folder links and the actor's revision commit together for the move batch. A partial edit also includes its favorite write. |
| Trash, restore, archive and hard delete | Commit each item's changes and revisions together. Hard delete resolves recipients before removing collection links, locks the cipher before deleting its links, and commits before deleting bytes. Organization purge commits its row changes and revisions before deleting attachment bytes. |
| Folder create, edit and delete | Commit the folder row, any link deletions and its owner's revision together. |
| Send save, reservation, counted access and delete | Each save or reservation includes the owner's revision. The access write still checks the maximum in the increment statement and revises only on success. Delete includes the Send and its OTP rows. |
| Attachment reservation, metadata correction and direct delete | Commit the metadata mutation and revisions together. Byte storage and deletion retain their relative order. |
| Collection, membership and group access | Save or remove the rows with their revisions. Collection renames and deletions now also revise members with group-only access. A member removal includes visibility changes from converting My Items. New organizations and collections can still commit in stages. |
| Emergency access save, status transition and delete | Commit the grant with the grantor's revision for saves and deletes. Conditional status transitions commit with the grantee's revision. |

PostgreSQL takes ordered `FOR NO KEY UPDATE` locks in a separate statement when more than one user is affected.
The subsequent set-based update reads a fresh snapshot after waiting. Single-user updates lock directly. Send saves,
counted access and personal attachment saves use a single PostgreSQL statement with a data-modifying CTE. Attachment
upserts lock the parent cipher before the attachment row. Hard deletion also locks the parent first. SQLite uses
`BEGIN IMMEDIATE` and set-based updates under its writer lock. The revision queue sorts and deduplicates recipients.
Dropping a request rolls back the open transaction before the connection returns to the pool.

On MySQL and MariaDB the outer transaction locks the entire user scope once in primary-key order before its first
write. Personal writes scope to their owners and actors. Organization writes that can change the audience include
the current membership, the actor and explicit incoming users. That bounds both old and new audiences for ciphers,
collections and groups. Collection access removal also locks existing direct grantees. Versioned access upgrades scope
to the members being updated. Emergency access locks both ends of the grant. Nested writes queue their actual
recipients. After acquiring the locks, the outer transaction resolves the scope again. If it grew during the wait,
the transaction rolls back and starts again, up to eight attempts, before any data write. The revision guard still
aborts a write that discovers an unplanned recipient after this validation.
The prelock serializes writes that share a user. In alternating MariaDB probes, same-user folder creation fell from
995 and 1,699 requests per second to 711 and 806. That throughput cost is accepted to avoid foreign-key lock upgrades
on the revision row.

InnoDB normally issues `SET TRANSACTION ISOLATION LEVEL READ COMMITTED` immediately before `BEGIN` for every shared
`DbConn::transaction`, including the import, share, organization purge and invitation transactions that predate DB-04.
PostgreSQL already runs those paths at READ COMMITTED. My Items provisioning still uses membership row locks and its
unique index. Counted Send access still uses one conditional increment. Attachment quota still uses a plain read.
When the pool detects `binlog_format=STATEMENT` at startup, it retains the deployment's configured isolation and still
takes the same ordered user locks. This preserves statement-based binary logging support. The startup warning explains
that MariaDB with snapshot isolation may return error 1020 on concurrent changes. The client can retry that request. Restart Vaultwarden after changing `binlog_format`. The pool samples the setting
once at startup. Changing the global setting to STATEMENT while Vaultwarden runs can break writes until restart.
DB-06 owns any per-connection detection.

The revision is the later of the application time sampled at the flush and the stored value truncated to
milliseconds plus one millisecond. The database compares under its write lock. The numeric wire format and stored
column types stay the same. Sustained bursts or a writer with a fast clock can put a user's revision ahead of wall
time, potentially by the entire clock error and until real time catches up. DB-04 imposes no clamp, since a clamp
could repeat or move the client revision backwards. LAB-01 owns reference deployment clock alignment. OBS-02 and
OBS-04 own detection and operator recovery for skew.

The timestamp is assigned before COMMIT. A client that starts a sync after that timestamp but while the transaction
is still uncommitted can get the old data and record a local sync-start time later than the revision that eventually
commits. If it misses the post-commit hint, a subsequent revision check can miss the edit. The PostgreSQL tests hold
COMMIT and verify that folder and cipher notifications arrive after it. COMMIT can wait for synchronous replication.
BUS-04 owns delivery of committed hints and BUS-05 owns recovery from missed hints. Personal import reads back its
flushed revision before COMMIT so a failed read rolls back the import. User-save notifications use the stored revision.

## PostgreSQL round trips

These are warm-connection counts from the standalone proxy. Each revised measured write now has one commit.

| Operation | DB-01 | DB-04 |
|---|---:|---:|
| Create own cipher | 18 | 16 |
| Edit own cipher | 20 | 19 |
| Edit own cipher with folder and favorite changes | 26 | 24 |
| Edit shared cipher, 2 recipients | 32 | 27 |
| Edit shared cipher, 2 recipients with overlapping grants | 34 | 27 |
| Edit shared cipher, 11 recipients | 50 | 27 |
| Import 1 / 10 / 100 personal ciphers | 14 / 59 / 509 | 14 / 50 / 410 |
| Create folder | 6 | 8 |
| Trash personal cipher | 9 | 10 |
| Delete text Send | 9 | 10 |
| Reserve personal attachment | 13 | 12 |
| Reserve file Send | 7 | 6 |
| Grant file Send | 5 | 3 |

Cipher edits replace repeated revision writes with one batch and resolve the shared audience once. New ciphers skip
the archive deletion for a row they cannot already have. Imports save that query per item and move their revision
write inside the existing transaction, with one read before commit for the notification date. Shared edits add one
ordered lock query, independent of recipient count. Folder creation, trash, and text Send deletion make an explicit
BEGIN and COMMIT, replacing multiple autocommitted writes with one durable commit. The attachment and Send CTEs
combine data and revision writes. The Send grant also avoids its redundant second revision update.

The PostgreSQL fixtures cut the connection at each statement of own edit, shared edit with overlapping grants, and
delete, including after commit. The wire tests exercise concurrent edits and 60 edits against a future stored revision.
All four databases run the same parallel single-account and multi-account probes, including overlapping organization
cipher creation and editing, reversed group membership lists and reversed collection grants. On MySQL and MariaDB an
independent session holds the smallest affected UUID while a largest-UUID actor starts a cipher create. A second
session must be able to lock every larger UUID without waiting. The InnoDB fixtures also exercise the future revision
and run writes under statement-based binary logging. Rust tests cover ordering, deduplication, clock skew, emergency
access rollback, millisecond rollover and request cancellation.

## Remaining boundaries

[DB-05](DB-05-atomic-key-rotation.md) makes account-key rotation and password changes complete operations. It also
replaces the single PostgreSQL statement of Send and personal attachment saves with a transaction, so that they can be
refused after a rotation: 15 and 9 round trips instead of 12 and 6 in the table above. DB-06 owns conflict handling and the
transaction boundaries of compound organization creation and multi-item actions that still commit in stages.
Emergency access status transitions now try the conditional update once per transaction. Retrying just that
statement after an InnoDB deadlock could run outside the transaction that was rolled back. A transient database
failure is logged by the recovery-timeout job, its only production caller, which continues and retries on its next run. DB-06 owns general transaction retry policy.
DB-06 and BUS-04 own event, mail and notification ordering. FIL-03 owns byte and row consistency, including file Send
upload completion, which changes only stored bytes. Standalone hard deletes and organization purges release SQL locks before deleting bytes. A failed object removal
returns the storage error after SQL and revisions have committed, and can leave orphaned bytes for FIL-04 to reconcile.
The pause fixture proves that an independent writer can create a folder and log in while the object request is held.


## Organization locking costs and storage audit

On MySQL and MariaDB all members' logins can wait during an organization import. The review measured a 1,000-item
MariaDB import holding logins for 1.2–1.7 seconds, compared with about 0.2 seconds on the base. Membership size also
increases the cost of each organization write. Review medians on MariaDB were 17 to 38 ms at 1,000 members, 38 to
249 ms at 10,000 members, and 158 to 977 ms at 10,000 members with five writers. DB-06 owns reducing import lock time.

The organization-prelock audit covers cipher save/share/collection reassignment/archive/delete/purge, organization
import, collection save/delete/access replacement, group save/delete/access replacement, membership invitation,
editing/removal, and versioned recovery upgrades. These transaction bodies and their nested model calls perform SQL.
Cipher attachment metadata changes perform SQL only. Upload and attachment deletion perform byte operations after
their model transaction returns. Organization purge now collects attachments in the SQL transaction and deletes
them after COMMIT. Invitation mail and events remain after the invitation transaction returns. Events and
notifications on shared cipher edits remain after the transaction returns. No file, remote service or mail call
remains inside these organization-prelock transaction bodies.


## Scope contention and snapshot limits

Exhausting eight scope-growth attempts returns HTTP 503 with the IAM-04 response body
`{"error":"temporarily_unavailable"}`, `Retry-After: 5` and no-store. Scope growth is transient contention.
As with IAM-04's lock-timeout response, the request itself needs no correction. Each abandoned attempt rolls back
before the operation begins, so exhaustion writes nothing and retrying this request is safe.

This differs from main under invite bursts. With the previous three-attempt bound the independent review measured
12/91 MariaDB and 3/125 MySQL collection edits refused during a bulk invite of 300 addresses. With back-to-back
invites, organization creates were refused 206/687 versus 36/746 on main for MariaDB, and 106/557 versus 0/539 on
main for MySQL. Increasing the bound reduces this difference but does not eliminate bounded exhaustion.

At READ COMMITTED the late-recipient guard is the transaction's final backstop. Every queued revision must be
covered by the prelocked users. Proceeding after the last growth detection would therefore still roll back when
the operation queues a newly visible recipient. The black-box unplanned-recipient test checks that rollback and
the data it preserves. The implementation always rolls back on final growth, before running the operation.

With STATEMENT binary logging, Vaultwarden retains the server isolation. At REPEATABLE READ the scope recheck
can establish a snapshot before a late grant commits. That grant can be absent from the later recipient query,
so the late-recipient guard can miss it and the newly granted recipient can miss this revision. The guard test
explicitly skips this mode for that reason. The ordered prelock and atomicity of the data and revisions actually
queued still apply. DB-06 owns reducing this snapshot limitation.


The local 300-address probes measured the following refusal counts with three concurrent writers.

| Engine and workload | Three attempts | Eight attempts |
|---|---:|---:|
| MariaDB bulk invite, collection edits | 40/351 | 4/301 |
| MySQL bulk invite, collection edits | 10/462 | 0/527 |
| MySQL back-to-back invites, organization creates | 1/830 | 0/835 |
| MariaDB back-to-back invites, organization creates | 39/487 | 0/563 |

These are finite load samples. Eight attempts made exhaustion rare in these runs, with a remaining 1.3% refusal
rate for MariaDB bulk-invite edits. The opt-in burst fixture permits the documented 503 response and rejects
request-error responses for this contention.

A repeat eight-attempt MariaDB sample returned 2/300 (0.7%) bulk-edit refusals and 0/518 organization-create refusals.
