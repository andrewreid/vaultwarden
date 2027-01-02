# FIL-03 Incomplete upload and delete recovery

[FIL-03](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-03-specify-incomplete-upload-and-delete-recovery)
specifies what an interrupted upload or deletion of an attachment or a file Send leaves behind, how that is recognized,
and what repeating the operation does. It starts from `155207ec`, with [FIL-02](FIL-02-shared-storage.md) and
[DB-06](DB-06-compound-mutations.md) merged.

**Status:** specification. Behavior marked *after* is what this package implements. Results are added with the code.

**In short**

- Rows are committed before the first byte of an upload, and removed before the first byte of a deletion. With that order,
  the row and the object together identify almost every interrupted operation.
- Five outcomes can't be recognized from the row and the object. Four exist today and one would come from deleting bytes
  first. All five are **prevented** by how bytes are written and by the order of steps. None needs a record.
- **No durable pending state and no deletion retry is added.** An object without a row is always garbage of a finished
  deletion, so it is detectable as it is. [The case for an intent](#deletion-intents-considered-and-not-added) is set out below.

## States

A row is the `attachments` row, or the `sends` row with the file ID and size in `data`. The object is what is at the final key,
`<cipher>/<attachment>` or `<send>/<file>`.

| State | Row | Object | Meaning | Recognized by | Resolved by |
| --- | --- | --- | --- | --- | --- |
| **Valid** | Yes | Length equals the size in the row | Completed upload | Row and length | Nothing to do |
| **Pending** | Yes | None | Reserved, not uploaded | No object at the key | Upload again with the same reservation, or delete it. A Send also ends at its deletion date |
| **Mismatch** | Yes | Another length | Interrupted replacement with another size, or a file truncated by an earlier version | Length differs from the row | Attachment: upload again. Send: delete it |
| **Unreferenced** | No | Any | Deletion committed, its bytes remain | No row for the key | Delete the object. FIL-04 quarantines it first |
| **Staged** | Any | Unaffected | Bytes of an upload that wasn't published | A file in `.incomplete`, or an open multipart upload | Removed after 24 hours. Multipart: lifecycle rule |
| **Gone** | No | None | Completed deletion, or never existed | Neither | Nothing to do |

**Why an object without a row is unambiguous.** Each of these holds in the code after DB-06:

1. Every upload commits its row before it writes: v2 attachments and Sends when they are reserved, the legacy upload in its own
   transaction ([ciphers.rs:2013](../../src/api/core/ciphers.rs#L2013)).
2. Every deletion commits the removal of the row before it touches the object. See [deletion](#deletion).
3. An ID is never used again. Attachment IDs have 80 random bits below a cipher UUID, Send file IDs 256 below a Send UUID.
4. Nothing recreates a row. Size corrections and key updates reload it under the parent's lock (DB-06, H3).

So an upload that could still complete always has a row. The exception is a database that lost acknowledged commits, after an
asynchronous failover or a restore. Then a valid object can have no row. That isn't an interruption of an operation, and it is why
FIL-04 quarantines rather than deletes, and why FIL-05 pairs the database and object versions. No permission follows from an object.

For a scan this gives an order that needs no grace period for orphans: **list objects first, then read the rows from the writer**. A listed
object without a row at that later moment has been deleted. For missing bytes the order is rows first, then objects, and a missing object
can still be an upload in progress.

## Upload

The stages in the order of the code. A v2 attachment and a Send have two requests, **reserve** and **upload**. The legacy attachment upload
does both in one.

| # | Stage | v2 attachment | Legacy attachment | File Send |
| --- | --- | --- | --- | --- |
| U1 | Row committed, with the announced size | Reserve | Upload, with the actual size | Reserve |
| U2 | Notification and event | Reserve: cipher update, event | At U8 | Event at reserve |
| U3 | Request buffered in `TMP_FOLDER`, local to the replica | Yes | Before U1 | Yes |
| U4 | Checks | Access, quota, size ± 1 MiB, under the cipher's lock | Access, quota, name, key | Policy, name, ID, no object yet, exact size |
| U5 | Size corrected and committed | If it differs | – | – |
| U6 | Bytes written | Staged file or multipart parts | Same | Same |
| U7 | Bytes published at the final key | Replaces | New key | Only if nothing is there |
| U7a | *After:* row read again | Yes | Yes | Yes |
| U8 | Notification and answer | 200 | Cipher update, event, 200 | Owner revision, Send create, 200 |

There is no hash. The server checks only the length, and the client authenticates the content when it decrypts it.

**Today** U6 and U7 are one step on a local filesystem: bytes go straight to the final path. On S3, a file of up to 5 MiB is one `PUT`, and a larger
one appears with `CompleteMultipartUpload`. Attachments are written unconditionally, and Sends with `If-None-Match: *`.

### Interruptions

"Killed" includes a lost node. Where a stage is a database transaction, a lost connection before `COMMIT` rolls back.

| Interrupted at | Left behind | State | Retry by the client | Repeated cleanup |
| --- | --- | --- | --- | --- |
| U1, before commit, or a database error | Nothing | Gone | Reserves again | – |
| U1, ambiguous commit | Maybe a row. The client has no ID for it | Gone or Pending | Reserves again. The first stays listed, counts for the quota and can be deleted | Deleting it twice: the second answers 400 or 404 |
| Between U1 and U2 | Row, revision committed, no hint | Pending | Other devices see it with their next sync | As above |
| U3, killed | Row, and a file in the `TMP_FOLDER` of that replica | Pending | Any replica accepts the same upload | LAB-01 empties `TMP_FOLDER` before a start |
| U4, wrong size | Row removed, then the object as in a [deletion](#deletion) | Gone or Unreferenced | 400, then "doesn't exist" | As for a deletion |
| U5, before commit, or a database error | Row with the announced size | Pending, or Valid if this was a replacement | Same upload again | – |
| U5, committed or ambiguous, no bytes written | Row with the new size, and the earlier object if this was a replacement | Pending, or Mismatch | Same upload again makes it Valid. The earlier bytes stay whole and readable | – |
| U6, killed, filesystem | **Today: a truncated file at the final path, which is served with 200** ([C2](#outcomes-that-the-records-cant-tell-apart)). *After:* a file in `.incomplete` | *After:* Pending or Valid as before, plus Staged | Today a Send refuses the retry. *After:* accepted | A later upload removes staged files older than 24 hours |
| U6, killed, S3 | Open multipart upload | Pending or Valid as before, plus Staged | Accepted | `AbortIncompleteMultipartUpload` rule (H4) |
| U6, storage error, process alive | Today as if killed. *After:* the staged file is removed, and the multipart upload aborted | Pending or Valid as before | Accepted | – |
| U7, killed after the request was sent, S3 | The object appears or not, perhaps later | Pending, then Valid. **Today it can replace a later acknowledged upload** ([C3](#outcomes-that-the-records-cant-tell-apart)) | Attachment: accepted. Send: accepted, or 400 `File has already been uploaded.` if it did appear | – |
| U7, error or timeout without an answer, S3 | Same | Pending or Valid | Same | – |
| U7a to U8, killed | Row and object, no answer, no hint for a Send or legacy upload | Valid | Attachment: replaced with the same bytes. Send: 400 `File has already been uploaded.`, which is true | – |
| U7a, database error | Row and object | Valid | *After:* 503. Retry as above | – |

A client that gives up deletes its reservation, which is the normal deletion below.

### A second replica at the same time

| Race | Today | After |
| --- | --- | --- |
| Two uploads of one attachment, filesystem | Both 200, and the file can be the start of one and the end of the other ([C1](#outcomes-that-the-records-cant-tell-apart)) | Each replaces the whole file. The last one to publish is stored |
| Two uploads of one attachment with different sizes | Both 200. Row and object can belong to different ones: Mismatch | The one that finds another size in the row at U7a answers 400. Mismatch is possible until the client uploads again, and only after it was told |
| Two uploads of one Send | One 200, one 400 | Same |
| Deletion before U4 | 400 or 404, nothing written | Same |
| Deletion between U4 and U7 | S3: 200 and an Unreferenced object (H2). Filesystem: 200, and the file is gone | U7a finds no row, removes the object, and answers 400 `Attachment doesn't exist` or 404 |
| Deletion after U7a | The deletion removes the bytes | Same |
| Deletion while U7 was sent by a replica that is then killed | Unreferenced, later | Same. Nobody is left to check, so the scan of FIL-04 finds it |

**Why U7a closes H2 while the uploader lives.** The uploader publishes (P) and then reads the row (R). The deletion commits (D) and then removes
the object (X). If D precedes R, the uploader sees no row and removes its object. If R precedes D, then P precedes X, and the deletion removes it.
Both may remove it, which is harmless. This needs a store that is consistent between replicas, which FIL-02 requires, and a read from the writer.

## Deletion

After DB-06 every path removes rows first. Checked at `155207ec`:

| Path | Transaction | Then bytes | If the bytes fail |
| --- | --- | --- | --- |
| Attachment ([ciphers.rs:2909](../../src/api/core/ciphers.rs#L2909)) | Cipher lock, row, revisions | Object | Error. Today **without** the hint and event of the committed deletion |
| Wrong upload size, attachment and Send | Row, revisions | Object, or the folder of the Send | Error |
| Cipher, single and bulk ([ciphers.rs:2723](../../src/api/core/ciphers.rs#L2723)) | All items, rows and revisions | Each object, continuing after an error | Hints and events, then the first error |
| Personal and organization purge | All items | Same | Hint and event, then the first error |
| Organization deletion ([organization.rs:778](../../src/db/models/organization.rs#L778)) | One per cipher, then the rest | After each cipher | Stops with an error. The organization remains |
| Account deletion ([user.rs:621](../../src/db/models/user.rs#L621)) | One per Send and per cipher, then the rest | After each | Stops with an error. The account remains |
| Send ([sends.rs:690](../../src/api/core/sends.rs#L690)) | Send, codes and revision | Folder of the Send | Hint and event, then the error |
| Scheduled purge of Sends and trash | One per item, deadline checked again | After each | Logged. Coordinated jobs (JOB-05): an intent, retried |
| Legacy attachment share | **Deletes the old attachment, then uploads the new one** ([C4](#outcomes-that-the-records-cant-tell-apart)) | – | Nothing is uploaded |

### Row first, as the code does

| Interrupted at | Left behind | State | Retry by the client | Repeated cleanup |
| --- | --- | --- | --- | --- |
| Before commit, or a database error | Everything | Valid or Pending, as before | Accepted | – |
| Ambiguous commit | Everything, or only the object. Cleanup doesn't start | As before, or Unreferenced | Accepted, or "doesn't exist" | – |
| After commit, killed | Object | Unreferenced | 400 or 404: it doesn't exist | Removing the object twice: both succeed |
| Storage error or timeout | Object, or nothing if the answer was lost | Unreferenced or Gone | Same | Same |
| Folder of a Send partly removed | One file per Send, so nothing or the object | Unreferenced or Gone | Same | Same |
| Cascade over several items | Items before it: gone. That item: Unreferenced. Items after it: single and bulk requests have removed their rows too, and try each object. Account and organization deletion have not reached them | Each item has one of the states above | Account or organization: the same request continues with what is left. The account still exists, so it is a detectable incomplete deletion | Same |
| After the bytes, before the hint | Nothing | Gone | 400 or 404. Other devices see it with their next sync, as the revision was committed | Same |
| Second replica deletes the same | One commits. The other finds no row, or repeats the removal of the bytes | Gone | – | Same |

New access ends at the commit. A link that was issued before works until it expires, 60 to 300 seconds, as long as the bytes are there.

**When a deletion is reported as successful:** when the rows are committed and the object is gone. This is unchanged from DB-06. After a storage error the
rows stay deleted, other devices are told, and the request reports the error. The error says that bytes may remain, not that the item does.

### Bytes first

No path does this. Interrupted after the bytes, it would leave a row without an object, which is the state of a reservation that was never used. Nobody could
tell an interrupted deletion from a pending upload, and the item would still be offered for download. That is why the order is row first, and a test holds
each path to it. A store that lost the object leaves the same state, and so does a replica from before DB-06 that deletes a Send during a rolling
upgrade. Both are covered as a state: deleting it removes the row and succeeds on the missing object, and uploading again completes it.

## Outcomes that the records can't tell apart

| | Outcome | Why row and object don't show it | Proposal | New state |
| --- | --- | --- | --- | --- |
| **C1** | Two uploads of an attachment are mixed in one file (H1), filesystem | Right length, both acknowledged | Write to a staging file and rename it. An object is always the whole of one upload | None |
| **C2** | A truncated file at the final path (H5), filesystem | The length shows that it is short. Nothing shows whether its writer is still at it, so a retry may neither replace nor trust it, and downloads serve it with 200 | Same as C1. The final path never holds a partial file | None |
| **C3** | The write of a killed replica arrives after a later upload of the same attachment was acknowledged, and replaces it (H6), S3 | Complete object, right length, from an authorized upload. Just not the acknowledged one | Attachments are written with `If-None-Match: *`. If something is there, again with `If-Match` on what is there. A late write fails with 412 | None |
| **C4** | A legacy share is interrupted, or refused for its size, between the deletion and the upload | Same as a completed deletion. The attachment is lost unless the client still has it | Upload the new one first, with the quota of the old one credited, then delete the old one. Interrupted, both exist and are Valid | None |
| **C5** | Deletion with bytes first, interrupted | Same as Pending | Not produced. Keep row first | None |

Two more outcomes look similar and are recognizable:

- **Acknowledged upload without a row** (H2). Unreferenced, so it is detectable. But it was acknowledged, and a live process can clean it up at once. Hence U7a.
- **Row without an object because the store lost it.** An interruption can't cause this, as no path removes bytes before the row. The remedy is the same as for
  Pending, except that an older version may exist. A versioned bucket answers that, since a key that was never written has no versions. FIL-04 and FIL-05 own it.

### Staged local writes (C1, C2)

- Uploads to a local folder go through an OpenDAL operator with `atomic_write_dir` set to `<folder>/.incomplete`. Only uploads use it. Downloads, deletions and links
  keep the present operator, so a read-only folder can still be read. Being inside the folder puts it on the same file system, also for a shared mount.
- An attachment is published with a rename that replaces. A Send is published without replacing, with `RENAME_NOREPLACE` on Linux and a hard link elsewhere.
- OpenDAL syncs the file before the rename. The directory is synced after it, as otherwise a power failure could undo an acknowledged rename, which writing in place didn't risk.
- After an error the staged file is removed. What a killed process leaves is removed by a later upload to the same folder, if it wasn't modified for 24 hours. A replica that was
  paused for longer then fails to publish, and answers with an error. Removing the same file twice, or from two replicas, is harmless.
- A file system that can't do it, such as NFS for a Send or a union mount that puts both paths on different disks, makes OpenDAL answer `Unsupported` or `EXDEV`. The upload
  is then written in place as today, and that process doesn't try again for that folder. C1 and C2 remain there, and such a folder isn't supported for
  high availability. A truncated Send is a Mismatch, so it is detectable, and its owner has to delete it.

### Conditional writes of attachments (C3)

`If-None-Match: *` first. On 412 or 409, `HEAD`, then `If-Match` with that ETag, or `If-None-Match: *` if it is gone again. At most three writes, then 503.
Replacing an attachment therefore still works, as it does today, and the last upload to be accepted is stored. A write that is still on its way from a dead process names
a state that no longer exists.

An ETag is derived from the content. If an attachment is replaced with bytes that it had before, a late write that named those can still take effect. This needs three uploads
of two contents to one reservation with a crash in between. Clients upload to a reservation once, so it is accepted as a limit. A store that ignores `If-Match` behaves as today.

## Deletion intents, considered and not added

JOB-05 ([#51](https://github.com/andrewreid/vaultwarden/pull/51)) records an intent in `job_pending_effects` with each deletion by a purge job, and leaves files orphaned by API deletions to this package.
The same could be done here: the deleting transaction inserts `('send-file', <send>, '')` or `('attachment-file', <cipher>, <attachment>)` when coordinated jobs are selected, the request removes it
after the bytes, and the two purge jobs drain what is left. It would need no second mechanism and no change in standalone mode.

It isn't added, for these reasons:

1. **The records already tell the case apart.** Unreferenced has one meaning and one remedy. That is the criterion for adding state.
2. **It wouldn't replace the scan.** An intent is drained when the object is absent. A write that arrives afterwards from a killed uploader is Unreferenced without an intent. So are the files from
   before the upgrade and those of a standalone server. FIL-04 has to find them in any case, and finds these with them.
3. **It has a cost.** Two more writes for each deleted file in the transactions that DB-06 and FND-02 are trying to keep short, and a dependency of the vault API on the job schema.

What is given up: after a storage outage or a crash, the encrypted bytes of a deleted file stay until FIL-04 removes them, where an intent would remove them with the next purge. No new link can be issued for them.
If that delay isn't acceptable for coordinated deployments, the above is the smallest addition, and it has to wait for JOB-05. Nothing here depends on that table.

JOB-05's own intents are compatible: they are drained only if no row exists, and removing an absent object succeeds.

## Errors

| Condition | Answer |
| --- | --- |
| The storage fails temporarily: connection, timeout, 5xx, throttling, full disk | 503 with `Retry-After: 5` and `{"error":"temporarily_unavailable"}`. Nothing is recorded about it |
| The storage refuses: credentials, permissions, missing bucket | 400, as today |
| The row was deleted or changed during the upload | 400, or 404 for a Send |
| The database fails at U7a | 503 |

OpenDAL decides which errors are temporary. No object is read or written inside a transaction.

## Compatibility

| Change | Who sees it | Reason |
| --- | --- | --- |
| Uploads are staged in `.incomplete` in the attachments and Sends folders. Final paths, names and contents are the same. Replacing a file creates a new one rather than rewriting it, and needs space for both | Local filesystem, all databases | C1, C2 |
| An attachment or Send that is deleted or resized during its upload answers 400 or 404, rather than 200 | All, only in that race | H2 |
| An upload reads its row once more: one more SQL round trip. If the database fails there, 503 rather than 200 | All | H2 |
| Temporary storage errors of uploads and deletions answer 503 rather than 400 | All, only on failure | Failure contract |
| A single attachment deletion whose bytes fail still sends the cipher update and records the event | All, only on failure | Same as DB-06 for ciphers and Sends |
| The legacy share uploads before it deletes | All. Between both steps the item has both attachments. Events are in the other order | C4 |
| Attachment writes have a condition. Replacing one costs a `HEAD` and a second upload | S3 | C3 |
| A failed multipart upload is aborted | S3 | Leaves less behind |

No migration, setting, dependency or protected file changes. SQL statements other than the additional read are the same.

## Test plan

The interruptions run in two places. **`file-recovery`** is a new suite of the fault environment: two replicas and PostgreSQL, on a shared folder and on the S3 stub.
**`fil-03.test.mjs`** runs in the standalone baseline: one process and SQLite, on a local folder and on the S3 fixture. Each drill ends by classifying row and object into one of the states above,
repeating the operation through the other replica where there is one, and repeating the cleanup.

| Drill | Proves | Interrupted by |
| --- | --- | --- |
| `reservation: lost before and after commit` | U1 leaves Gone or Pending, and Pending can be completed or deleted | The PostgreSQL proxy cuts the connection before `COMMIT`, and after it |
| `size correction: lost before and after commit` | U5 leaves the earlier bytes whole. Mismatch is recognized, and a retry makes it Valid | Same |
| `killed while storing, each type and size` | C2: nothing at the final key, a link finds nothing, and the retry is accepted, also for a Send | Filesystem: `SIGSTOP` once the staged file has bytes, then `SIGKILL`. S3: request held at `PUT`, `PART` and `COMPLETE`, then `SIGKILL` |
| `killed after storing, before the answer` | Valid, and what a retry answers | `SIGSTOP` and `SIGKILL` with the read at U7a held by the proxy |
| `storage error while storing` | No staged file or multipart upload stays. 503 or 400 | The stub answers 500 and 403. Filesystem: permissions |
| `two uploads of one attachment` | C1: the file is one of both, never a mix. Different sizes: the loser is told | One replica stopped with a partial staged file |
| `late write of a killed replica` | C3: the acknowledged bytes stay, for `PUT` and `COMPLETE`, and for first writes and replacements | Request held, replica killed, retry on the other, request released |
| `deleted during an upload` | H2: no object, no row, 400 or 404 on both storages, for attachment, cipher and Send deletion | Upload held at U7, deletion on the other replica |
| `deletion: lost before and after commit, each path` | Row first: as before, or Unreferenced. Never a row without bytes | Proxy at `COMMIT`, for each deletion path in the table above |
| `deletion: killed or failed at the object` | Unreferenced, hints and events sent if alive, no new link | `DELETE` and `LIST` held and the replica killed, or answered with 500 |
| `bytes first` | The state is Pending. Deleting it twice and uploading again both work. No path produces it | Object removed from outside. Order observed while the `DELETE` is held |
| `account and organization deletion continue` | An interrupted cascade continues with the same request | Storage error at one object, then repeated |
| `repeated cleanup` | Removing each leftover twice, and from both replicas at once, succeeds and touches nothing else | Concurrent deletions |
| `staged leftovers` | Older than 24 hours: removed by the next upload. Younger: kept. A paused writer whose file was removed answers with an error and publishes nothing | Modification time set back |
| `legacy share` | C4: interrupted at each step, the old attachment or both are Valid. Quota at its limit still passes | Storage error and kill at the upload |
| `file system without staging` | The upload is written in place and succeeds | `.incomplete` linked to another file system, Linux |
| `scheduled purges` | As before, or Unreferenced, and a later run is harmless | Kill at the held `DELETE` |

Unit tests cover the decision between temporary and permanent errors, the fallback, the condition chosen after 412 and 409, and the removal of old staged files. The hazards H1, H2, H5 and H6 that `shared-storage` pins today turn into
assertions that they don't occur. Mutants cover the order of steps, the conditions, the check at U7a and the age limit.

## Hand-offs

| To | What |
| --- | --- |
| FIL-04 | Find and resolve Unreferenced, Mismatch and lost objects. Order of reading as in [States](#states). Skip `.incomplete`. Open multipart uploads (H4). Quarantine, as a database that lost commits also leaves objects without rows |
| FIL-05 | Objects whose rows a restore removed or brought back. Versioned buckets, in which a deletion keeps the bytes |
| AVL-01 | It expects a durable mapping from a download link to the exact version that it was issued for. This package guarantees that a link reads one complete upload, not which one if the attachment was replaced. Clients don't replace, so nothing is recorded for it |
| LAB-01 | `TMP_FOLDER` leftovers, the lifecycle rule, `If-Match` in the qualification of a store, and file systems without staged writes |
