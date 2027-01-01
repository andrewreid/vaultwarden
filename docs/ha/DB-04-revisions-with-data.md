# DB-04 Commit revisions with their data

DB-04 closes hazards 7 and 8 in [DB-01](DB-01-consistency-boundaries.md). Each SQL mutation commits its affected
users' revision dates in the same transaction. An error writing a revision rolls the data back. Losing the commit
response can leave the whole change committed.

| Operation | Transaction boundary |
|---|---|
| Cipher create and edit | Cipher, attachment metadata, folder, favorite and archive writes. The acting user's metadata and the cipher's vault audience contribute to one revision batch. |
| Share, import and collection assignment | Use the existing transaction for each share, each import and each collection-assignment request. Queue the users gaining or losing visibility, including direct and group grants and My Items owners. |
| Move and partial edit | Folder links and the actor's revision commit together for the move batch. A partial edit also includes its favorite write. |
| Trash, restore, archive and hard delete | Commit each item's changes and revisions together. Hard delete resolves recipients before removing collection links. Organization purge keeps its existing enclosing transaction. |
| Folder create, edit and delete | Commit the folder row, any link deletions and its owner's revision together. |
| Send save, reservation, counted access and delete | Each save or reservation includes the owner's revision. The access write still checks the maximum in the increment statement and revises only on success. Delete includes the Send and its OTP rows. |
| Attachment reservation, metadata correction and direct delete | Commit the metadata mutation and revisions together. Byte storage and deletion retain their relative order. |
| Collection, membership and group access | Save or remove the rows with their revisions. Existing edit, invite and group transactions include their full revision batch. A member removal also includes the visibility changes from converting My Items. New organizations and collections can still commit in stages. |

PostgreSQL locks the users in UUID order with `FOR NO KEY UPDATE` and revises them in one set-based statement before
commit. Single-row Send saves, counted access and personal attachment saves use one PostgreSQL statement with a
data-modifying CTE and the owner's revision. MySQL and MariaDB use an ordered primary-index update in the mutation
transaction. SQLite uses `BEGIN IMMEDIATE` and set-based updates under its single writer lock. The revision queue
sorts and deduplicates UUIDs before writing. Dropping a request rolls its open transaction back before the connection
returns to the pool.

The stored revision advances to the later of the application time sampled at the flush and the stored value
truncated to milliseconds plus one millisecond. The database compares against the row under its write lock, so
concurrent writers and backwards application clocks still advance the value returned by `/api/accounts/revision-date`.
A sufficiently fast burst can put the revision ahead of the wall clock. Column types and client formatting are unchanged.

## PostgreSQL round trips

These are warm-connection counts from the standalone proxy. Each revised measured write now has one commit.

| Operation | DB-01 | DB-04 |
|---|---:|---:|
| Create own cipher | 18 | 16 |
| Edit own cipher | 20 | 19 |
| Edit own cipher with folder and favorite changes | 26 | 24 |
| Edit shared cipher, 2 recipients | 32 | 26 |
| Edit shared cipher, 2 recipients with overlapping grants | 34 | 26 |
| Edit shared cipher, 11 recipients | 50 | 26 |
| Import 1 / 10 / 100 personal ciphers | 14 / 59 / 509 | 13 / 49 / 409 |
| Reserve personal attachment | 13 | 12 |
| Reserve file Send | 7 | 6 |
| Grant file Send | 5 | 3 |

Cipher edits replace repeated revision writes with one batch and resolve the shared audience once. New ciphers skip
the archive deletion for a row they cannot already have. Imports save that query per item and move their revision
write inside the existing transaction. The attachment and Send CTEs combine data and revision writes. The Send grant
also avoids its redundant second revision update.

The PostgreSQL fixtures cut the connection at each statement of own edit, shared edit with overlapping grants, and
delete, including after commit. The wire tests exercise concurrent edits and 60 edits against a future stored revision.
Rust tests cover ordering, deduplication, clock skew, millisecond rollover and cancellation with pool reuse.

## Remaining boundaries

DB-05 owns account-key rotation and password changes as complete operations. DB-06 owns conflict handling and the
transaction boundaries of compound organization creation and multi-item actions that still commit in stages.
DB-06 and BUS-04 own event, mail and notification ordering. FIL-03 owns byte and row consistency, including file Send
upload completion, which changes only stored bytes. While a hard delete is waiting on storage, other connections see
the last committed cipher and attachment rows. A later SQL failure can roll attachment rows back after bytes have
been deleted. A standalone hard delete that hits a storage error still commits the SQL deletions already performed,
now with their revision. Organization purge rolls those SQL changes back as before.
