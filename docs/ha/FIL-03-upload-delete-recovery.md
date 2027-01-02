# FIL-03 Incomplete upload and delete recovery

[FIL-03](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-03-specify-incomplete-upload-and-delete-recovery)
specifies what an interrupted upload or deletion of an attachment or a file Send leaves behind, how that is recognized,
and what repeating the operation does. It starts from `155207ec`, with [FIL-02](FIL-02-shared-storage.md) and
[DB-06](DB-06-compound-mutations.md) merged. Source lines refer to that commit.

**Status:** specification, second revision. Nothing in it is implemented yet. [What changed](#changes-since-the-first-revision) since the first.

**In short**

- Rows are committed before the first byte of an upload, and removed before the first byte of a deletion. With that order the row and the
  object together identify an interrupted operation, **provided that a removed row never returns**. Today a key rotation can bring one back.
  [DB-05](#rows-that-return) closes that, and nothing may remove bytes automatically before it has landed.
- In **HA mode** an object is published once, whole, and only if nothing is at its key. No later write can replace what was acknowledged.
  A replica refuses to start on a storage that can't do that.
- **Standalone keeps today's behavior**, except for two defects that one process can hit. They are [listed](#standalone).
- **No durable pending state and no deletion intent is added.** What the records can't tell apart is stated, with the reason why it needs no state.

**HA mode** means that the server runs with a provider selection other than the default, which is `selection().independent` in
[provider.rs](../../src/provider.rs). Today that is `VW_HA_CONFIG_MODE=managed`. Two servers with default settings that share a folder are standalone
servers here. That was never supported, and FIL-02's hazards remain for them.

## States

A row is the `attachments` row, or the `sends` row with the file ID and size in `data`. The object is what is at the final key,
`<cipher>/<attachment>` or `<send>/<file>`.

| State | Row | Object | Meaning | Resolved by |
| --- | --- | --- | --- | --- |
| **Valid** | Yes | Length equals the size in the row | Completed upload | Nothing to do |
| **Absent** | Yes | None | Reserved and not uploaded. [Not only that](#what-an-absent-object-doesnt-tell) | Uploading to the same reservation, or deleting it. A Send also ends at its deletion date |
| **Mismatch** | Yes | Another length | HA mode: the size correction after an upload is missing. Standalone: also a truncated file | Deleting it. In standalone an attachment can be uploaded again |
| **Unreferenced** | No | Any | Deletion committed, its bytes remain | FIL-04, [under its preconditions](#before-anything-removes-bytes) |
| **Staged** | Any | Unaffected | Bytes of an upload that wasn't published: a file in `.incomplete`, or an open multipart upload | FIL-04, and a lifecycle rule for multipart uploads |
| **Gone** | No | None | Completed deletion, or never existed | Nothing to do |

An object without a row is the leftover of a deletion, because:

1. Every upload commits its row before it writes: v2 attachments and Sends when they are reserved, the legacy upload in its own transaction
   ([ciphers.rs:2114](../../src/api/core/ciphers.rs#L2114)).
2. Every deletion commits the removal of the row before it touches the object, see [Deletion](#deletion).
3. An ID is never issued twice. Attachment IDs have 80 random bits below a cipher UUID, Send file IDs 256 below a Send UUID.
4. A removed row doesn't return. **This doesn't hold today.**

### Rows that return

`rotate_account` reads all Sends of the account at [accounts.rs:1732](../../src/api/core/accounts.rs#L1732), and saves them at
[:1860](../../src/api/core/accounts.rs#L1860) with an upsert ([send.rs:223](../../src/db/models/send.rs#L223)), without a transaction around both.
A Send that is deleted in between comes back under the same key.

| Deleted Send comes back | Then |
| --- | --- |
| Before its bytes are removed, or they stay | It is Valid again. The deletion was acknowledged, and the file can be downloaded |
| After its bytes were removed | It is Absent, like a reservation that wasn't used |

So an absent row isn't proof of a deletion. That undermines the read after an upload below, the same check in JOB-05 (`src/jobs/shared_handlers/effects.rs`),
and every later cleanup.

**Dependency: [DB-05](https://github.com/andrewreid/vaultwarden/pull/42).** What this package needs from it: a rotation writes only Sends and items that exist, and are
still owned by the account, in the transaction that writes them. At `05c4d0a2` its `rotate_stored_data` already meets that. It locks the account, refuses with 409 if the account
was revised since the request authenticated, and only then reads the rows that it writes. Every deletion of a Send revises the account in its own transaction. It still uses the
upsert. A key-only update would make the same property hold by itself, without the lock.

**Other paths** that save a model which was read earlier, checked at `155207ec`:

| Path | Can a deleted row return? |
| --- | --- |
| Send: edit, remove password | No. Loaded with `Send::lock` in the transaction that saves it |
| Cipher: rotation ([accounts.rs:1871](../../src/api/core/accounts.rs#L1871), [ciphers.rs:750](../../src/api/core/ciphers.rs#L750)) | **Yes, the item**, from the same kind of snapshot. Also closed by DB-05 |
| Attachment: rotation, edit and share of its item | No. It is read after the item was written or locked in the same transaction ([ciphers.rs:755](../../src/api/core/ciphers.rs#L755)), and a deletion needs that lock. An item that returns comes back without its attachments |
| Attachment: size correction | No, since DB-06. On PostgreSQL the insert also needs the cipher row |
| Cipher: edit, share, move, trash, restore | No. `Cipher::lock` in the same transaction |
| Test seeding (`unsafe_test_mode`) | It creates IDs that the request names, and refuses those that exist. Not in a release |

### Before anything removes bytes

This package removes bytes only in the request that deleted the row, and in an upload that finds its row deleted. Anything that finds bytes later and removes them, which is FIL-04,
needs all of these:

- DB-05 is merged, **and no server from before it can still write.** During a cutover an old version can bring rows back, and write bytes at any time.
  Before DB-06, some paths also removed bytes before rows.
- The database didn't lose acknowledged commits. After a restore, or a failover to a replica that was behind, a valid object can have no row.
- The same database and store belong together, see [restores](#restores).
- The absence is found again. A listing can miss or repeat an object, and a write that is still on its way can add one. So: list objects, read rows from the writer, and do both again
  before anything is quarantined.

Until then, Unreferenced is a finding to report.

### What an absent object doesn't tell

A row without an object can be one of these, and the records don't say which:

| | Told apart? | Consequence |
| --- | --- | --- |
| An upload is under way | No | None. It completes or fails by itself |
| The client gave up | No. A Send has a creation date, an attachment has none | It counts for the quota and is listed until it is deleted. Nobody but its owner knows whether it is still wanted |
| The store lost the object | No. A versioned bucket can, as a key that was never written has no versions | FIL-05. The remedy is a backup, which a reservation doesn't have |
| A Send that a rotation brought back | No | Closed by DB-05 |

An interruption only causes the first two, and neither needs a repair. Telling the third apart would need a mark for a completed upload, such as the `Validated` of upstream. It
would be a column in a table that standalone shares, for a failure that isn't an interruption of an operation. It isn't added, and the limit is handed to FIL-04 and FIL-05: **a scan can report a
missing object, and never decide from it that data was lost, nor that it wasn't.**

### Restores

In HA mode a key gets one content, once. So a database and a store from different times can disagree about what exists, not about what is in it. Two cases are left where a restored
object has the right length and other bytes: attachments that were replaced while the server was standalone, and a reservation that was uploaded, then lost in the store, then uploaded
again with other content. The server stores no hash, and can't see it. A client does, when it decrypts.

## Who retries an upload

Whether a second upload to the same reservation may be refused depends on what clients do. Read on 2027-01-03, on `main` of each:

| Client | One upload | After an error |
| --- | --- | --- |
| Web, extension, desktop, CLI (`clients` at `625c544e`) | One `POST` for a direct upload, no retry (`bitwarden-file-upload.service.ts`) | `FileUploadService.upload` calls `rollback`, which **deletes the attachment**. Sends do the same (`send-api.service.ts`) |
| Android (`android` at `7cec4c3c`) | One `POST` (`CiphersServiceImpl.uploadAttachment`) | `CipherManagerImpl.uploadAttachmentAndCleanUp` removes the attachment |
| iOS (`ios` at `52cb514f`) | One `POST` (`CipherService.saveAttachmentWithServer`) | The error is shown. The reservation stays |

**Trying again is a new reservation in all of them.** The legacy upload gets a new ID with each request. Upstream's server writes again at the same key (`LocalAttachmentStorageService`
uses `File.Create`), and no client depends on that. File Sends already refuse a second upload here, with the same client flow.

What remains is an HTTP stack or a proxy that sends a `POST` again after a lost connection. If the first one was stored, the second gets 400, and the client deletes the reservation or shows
an error. The user was never told that the upload succeeded, so nothing acknowledged is lost. Comparing the bytes and answering 200 would be correct too. It means reading up to 525 MB back from the store, for a
case that ends consistently without it.

So HA mode uses **create-only publication for attachments too**, and no new state. The alternative, a key per attempt with the winner recorded in SQL, would need a column or an
extension table that every download, deletion and scan reads, and it would only preserve a replacement that no client performs.

## Upload

A v2 attachment and a Send have two requests, **reserve** and **upload**. The legacy attachment upload does both in one.

| # | Stage in HA mode | v2 attachment | Legacy attachment | File Send |
| --- | --- | --- | --- | --- |
| U1 | Row committed | Reserve, announced size | Upload, actual size | Reserve, announced size |
| U2 | Event, and for attachments the cipher update | Reserve | At U8 | Reserve, event only |
| U3 | Request buffered in `TMP_FOLDER`, local to the replica | Yes | Before U1 | Yes |
| U4 | Checks. **First, outside any transaction: no object is at the key** | New. Then access, quota, size within 1 MiB | Access, quota, name, key. The key is new | As today |
| U5 | Bytes written: a staged file, or multipart parts | Yes | Yes | Yes |
| U6 | **Published, only if nothing is at the key**, and the folders synced | Yes | Yes | Yes |
| U7 | **Row read again**, from the writer. Size corrected if it differs | Yes | Yes | Yes, without a correction |
| U8 | Notification and answer | 200 | Cipher update, event, 200 | Owner revision, Send create, 200 |

Standalone has today's order: the size is corrected before the bytes are written, they are written to the final path, an attachment replaces what is there, and U7 doesn't exist.

**The size is corrected after the publication**, because only one upload can publish. That one alone knows the length of the object, so a competing upload can't change the row of an
acknowledged one. The correction locks the item and reloads the row, as DB-06 does. If the process dies before it, the row has the announced size, and the object is up to 1 MiB longer or shorter: Mismatch. Official clients
announce the exact size. The quota was checked with the actual size at U4.

### The publication

| | Filesystem | S3 |
| --- | --- | --- |
| U5 | OpenDAL with `atomic_write_dir` at `<folder>/.incomplete`. The name is the file ID and 8 random characters, opened with `O_EXCL` | `PUT`, or parts from 5 MiB |
| U6 | The file is synced, then `renameat2` with `RENAME_NOREPLACE` on Linux, or a hard link elsewhere. Then the item's folder and the attachments or Sends folder are synced, as either entry can be new | `If-None-Match: *` on the `PUT` or on `CompleteMultipartUpload` |
| Something is there | `File has already been uploaded.` Nothing is replaced | 412, the same |
| Conflict | – | 409. The outcome is unknown: 503. It isn't repeated, as AWS requires a new multipart upload after it |
| Interrupted | The file stays in `.incomplete` | The parts stay. An aborted upload is tried once, and its failure is only logged |

- An upload is acknowledged after the folders are synced. Without that, a power failure can undo the entry of an acknowledged file. Today a new file has that gap too.
- There is **no fallback** in HA mode. If the storage answers `Unsupported`, or `EXDEV` because an item's folder is a mount of its own, the upload fails and nothing is at the final key.
- A staged file is only removed by its own writer. There is no sweep by age in this package: a paused writer can be as old as an abandoned file. If FIL-04 removes one whose writer is alive, the
  publication fails with `ENOENT` and isn't acknowledged. Removing one twice is harmless, as its name is used by one upload only.
- No ETag is used as a condition anywhere, so an ETag that repeats has no meaning here.

### The check at startup

In HA mode the server tries the primitive on the attachments and the Sends folder before it serves:

1. Publish a small object under `.incomplete/`, with a random name, only if nothing is there. It has to succeed.
2. Publish at the same key again. It has to be refused, as something that exists.
3. On S3, the same with a multipart upload of 5 MiB and one byte, as completion is a separate operation. AWS and Cloudflare R2 document the condition for both. **The review found it documented by MinIO for `PUT` and for the start of an upload
   only, and could not confirm it for Ceph RGW, B2 and Garage.**
4. On a filesystem, sync the folders. Then remove the object.

| Result | Server |
| --- | --- |
| A write replaces what is there, or the operation isn't supported | Doesn't start. Exit code 12, naming the setting and the missing property |
| The storage can't be reached | Starts. Files answer 503, and each upload tries the check again until it has passed once. An outage of the store shouldn't keep a vault from starting |
| Passed | Not repeated until the next start |

It costs 5 MiB and a few requests for each folder at each start. What it **can't** show: that two conditional writes at the same moment have one winner, that both replicas use the same storage, or that an item's folder isn't a mount. The first belongs to
the qualification in LAB-01, the second to AVL-03. On Linux it refuses NFS, which doesn't support `RENAME_NOREPLACE`. NFS wasn't qualified by FIL-02 either. It also refuses Windows, where folders can't be synced.

### The read at U7

It is one query outside of any transaction. For an attachment by its ID and cipher, for a Send by its ID **without the owner**, with the file ID from `data`. It uses functions that return the SQL error.
`Attachment::find_by_id` ([attachment.rs:226](../../src/db/models/attachment.rs#L226)) and `Send::find_by_uuid_and_user` ([send.rs:409](../../src/db/models/send.rs#L409)) turn an error into "no row", which here would delete the
file of a row that exists.

| Row | Publication | The object | Answer |
| --- | --- | --- | --- |
| Query failed | Any | **Untouched** | 503 |
| There, same size | Done | Stays | 200 |
| There, other size | Done | Stays. The size is corrected | 200, or 503 if that fails |
| There | Refused, something exists | Stays | 400 `File has already been uploaded.` |
| There | Failed temporarily, or 409 | Whatever the store made of it | 503 |
| There | Failed for good | Nothing | 400, as today |
| Confirmed absent | Any | Removed, outside of a transaction | 400 `Attachment doesn't exist`, or 404 for a Send |
| Confirmed absent, and the removal fails temporarily | Any | Unreferenced | 503 |
| Confirmed absent, and the removal is refused | Any | Unreferenced, and logged | 400 or 404 |

- **Only the existence, the file and the size are compared.** An item that is shared during the upload keeps its ID and its file key. Its owner changes, and so can the name and the wrapped key of the attachment. The content is encrypted with the attachment key,
  which stays the same, so the upload completes. Access was decided at U4 and isn't checked again, like today.
- **Why it closes H2 while the uploader lives.** The uploader publishes (P), then reads the row (R). The deletion commits (D), then removes the object (X). If D precedes R, the uploader sees no row and removes its object. If R precedes D, then P precedes X, and the
  deletion removes it. Both may remove it, which is harmless, as the key isn't used again. This needs DB-05 for Sends, a consistent store, and a read from the writer.
- If nobody is left to read, the object is Unreferenced.

### Interruptions

"Killed" includes a lost node. All in HA mode.

| Interrupted at | Left behind | State | The same upload again | Repeated cleanup |
| --- | --- | --- | --- | --- |
| U1, before commit, or a database error | Nothing | Gone | Reserves again | – |
| U1, ambiguous commit | Maybe a row. The client has no ID for it | Gone or Absent | Reserves again. The first stays listed until it is deleted | The second deletion answers 400 or 404 |
| Between U1 and U2, or U2 and U3 | Row, revision committed, no hint or no event | Absent | Accepted. Other devices see it with their next sync | As above |
| U3, killed | Row, and a file in the `TMP_FOLDER` of that replica | Absent | Accepted by any replica | LAB-01 empties `TMP_FOLDER` before a start |
| U4, wrong size | Row removed, then the object, as in a [deletion](#deletion) | Gone or Unreferenced | 400 or 404 | As for a deletion |
| U5, killed | Staged file or open multipart upload | Absent, and Staged | Accepted | FIL-04, lifecycle rule |
| U5, storage error | Nothing, or Staged if the abort failed too | Absent | Accepted | Same |
| U6, killed or no answer | The object appears or not, perhaps later | Absent, then Valid | Accepted, or 400 if it did appear. **Whichever comes second is refused** | – |
| U7, killed or the database fails | Row and object | Valid or Mismatch | 400 `File has already been uploaded.` | Deleting it removes both |
| U8, killed | Row and object. No hint for a Send or a legacy upload | Valid | Same | – |

### Two uploads to one reservation

| Race | Outcome |
| --- | --- |
| A is paused before it publishes. B publishes and gets 200. A continues | A is refused. The bytes and the size of B stay. It doesn't matter whether A lives to read the row |
| The same with different sizes | Same, as A hasn't touched the row |
| A is killed with its request on the way, B gets 200, then the store handles the one of A | 412 for A |
| The request of A is handled first | B gets 400. What is stored is complete, and was never acknowledged. The client deletes it or reports the error |
| B gets 200, the attachment is deleted, then the store handles the request of A | Unreferenced |
| B announces a size outside the leeway after A is stored | 400 by the check at U4, and nothing is deleted. If both pass that check at once, the reservation is deleted as today, rows first |

## Deletion

Every path removes rows first. Checked at `155207ec`, and confirmed by the review:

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
| Legacy attachment share | **Deletes the old attachment, then uploads the new one** | – | Nothing is uploaded |

| Interrupted at | Left behind | State | The same deletion again | Repeated cleanup |
| --- | --- | --- | --- | --- |
| Before commit, or a database error | Everything | As before | Accepted | – |
| Ambiguous commit | Everything, or only the object. Cleanup doesn't start | As before, or Unreferenced | Accepted, or 400 or 404 | – |
| After commit, killed | Object | Unreferenced | 400 or 404: it doesn't exist | Removing the object twice: both succeed |
| Storage error or timeout | Object, or nothing if the answer was lost | Unreferenced or Gone | Same | Same |
| Cascade over several items | Before it: gone. That item: Unreferenced. After it: single and bulk requests have removed the rows too, and try each object. Account and organization deletion have not reached them | Each item has one of the states | Account or organization: continues with what is left | Same |
| After the bytes, before the hint | Nothing | Gone | 400 or 404. Other devices see it with their next sync, as the revision is committed | Same |
| Power failure after the object was unlinked | The file can come back, as the folder isn't synced after a deletion | Unreferenced | Same | Same |
| A second replica deletes the same | One commits. The other finds no row, or repeats the removal of the bytes | Gone | – | Same |

**An error after the commit says that bytes may remain, not that the item does.** In HA mode a temporary one is 503, and a client that follows `Retry-After` then gets 400 or 404, which is the truth.

**Bytes first** isn't done by any path. Interrupted, it would leave a row that is still offered for download, in the state of an unused reservation. A test reverses the order on purpose to show that.

### What remains after a deletion

Limits for the owner to accept. No mechanism is added for them.

- **A link that was issued works while the bytes are there.** Local links last 60 seconds for attachments and 120 for Sends, plus 30 seconds of leeway for the clock. S3 links last 60 and 300 seconds. A request that was authorized before the deletion committed can still
  sign its link after it.
- So if the removal of the bytes fails, a link keeps working until it expires. No new one is issued without a row.
- After an outage or a crash, the encrypted bytes of a deleted file stay until FIL-04 removes them. Nothing retries before that, except for the purge jobs of JOB-05.
- **On a versioned bucket a deletion only hides the object.** The older version stays, and an ordinary listing doesn't show it. FIL-05 and the lifecycle rules of the bucket decide how long.

## Legacy attachment share

`POST /ciphers/<id>/attachment/<attachment>/share` deletes the old attachment and then uploads the new one ([ciphers.rs:2241](../../src/api/core/ciphers.rs#L2241)). If the upload is refused or fails, the attachment is lost. That needs one process and one request: with the
quota used up by other files, without a file name or a key, with a full disk, or with a restart in between. **No current official client calls it**: `clients` still declares it without a caller, Android's service has no caller in the app, and iOS doesn't have it.

The new order, in every mode:

| # | Step | Interrupted after it |
| --- | --- | --- |
| S1 | One transaction under the lock of the item: the old attachment exists and belongs to it, the user may **edit and delete** it, name and key are there, and the quota has room for the new one **beside the old one**. Then the new row is committed | Both rows. The new one is Absent |
| S2 | The new bytes are stored as for any legacy upload, then cipher update and event | Both are Valid. Nothing says that they belong together |
| S3 | A second transaction checks the right to delete again, and removes the old row. Its bytes follow, then cipher update and event | The old object is Unreferenced |

- Checking both rights first keeps the present rule: today the right to delete ([cipher.rs:1182](../../src/db/models/cipher.rs#L1182)) is checked before anything else, and it isn't the same as the right to edit ([:1168](../../src/db/models/cipher.rs#L1168)).
- **No quota is credited.** A credit could be used several times by concurrent requests. So the share needs room for both, where today the old one makes room. If it is refused, the old one is still there.
- **It can't be resumed.** Repeating it after S1 or S2 creates another attachment. What remains is listed, and the user can delete it. An ID that ties both together would be new state for an endpoint without a client.
- If another request deleted the old one in the meantime, S3 has nothing to do and the share succeeds. If the user lost the right to delete it, the answer is 400 and both remain.
- **If S3 commits and its bytes can't be removed, the answer is 200** with the item, and the error is logged. The share is complete, and a retry with the old ID could only fail.

## Standalone

On a local filesystem and on S3 these stay as they are: where and how files are written, replacing an attachment, the order of the size correction, the number of queries of an upload, statuses, and the folder contents. Two things change, in
every mode, since one process is enough to hit them:

| Change | Who sees it | The defect, with one process |
| --- | --- | --- |
| The legacy share uploads before it deletes, as [above](#legacy-attachment-share). For a moment the item has both, the quota has to have room for both, and the order of the events is reversed | All databases and storages, callers of that endpoint | One request: the old attachment is deleted, then the quota check refuses the new one. The answer is an error, and the attachment is gone |
| If a single attachment is deleted and its bytes can't be removed, the cipher update is sent and the event recorded before the error is returned. The error stays 400 | All, only after a storage error | One request: the row is gone and committed, the folder isn't writable. Other devices aren't told, and the organization's log doesn't have the deletion. DB-06 fixed the same for items and Sends |

What a standalone server keeps, and why that is acceptable under "a valid object or a detectable incomplete operation":

| Kept | With one process | Why |
| --- | --- | --- |
| H5, a truncated file | Killed or out of disk while it writes | Detectable: the length differs from the row. An attachment can be uploaded again. A Send has to be deleted, which clients do after an error |
| H2, an object after a deletion | The upload passes its check, the deletion commits and removes nothing, then the file is created. On a filesystem that is a moment, on S3 the whole transfer | Detectable: no row. The 200 is true for the moment before the deletion |
| H1, mixed bytes | Two uploads to one reservation at the same time | Not detectable. It takes a client that sends two different files to one reservation, and none does |
| H6, a late write | A request to S3 outlives its process, and the client uploads again to the same reservation after the restart | Same: different files to one reservation |
| 400 for a storage that is down | – | Web clients show both as an error, and nothing reads `Retry-After` for it. So 503 would be a difference without a use |

**HA mode only**, with the reason: staging, create-only publication, syncing folders, the check at startup, the read at U7, the correction of the size after the publication, aborting multipart uploads, and 503 for temporary errors.

Staging has side effects for the operator of an HA filesystem. A file is created in `.incomplete` and then moved, so a group or a default ACL that it would inherit comes from there, and not from the folder that it ends up in. The process has to
be able to create `.incomplete` in both folders. A backup of the folder can copy what is in there, and may leave it out. It is encrypted content like the rest, and a restore doesn't need it.

No migration, setting, dependency or protected file changes.

## Outcomes that the records can't tell apart

| | Outcome | HA mode | Standalone | New state |
| --- | --- | --- | --- | --- |
| **C1** | Two uploads are mixed in one file (H1) | Prevented: staged and published whole | Kept | None |
| **C2** | A truncated file whose writer may still be at it (H5) | Prevented: the final key never has part of a file | Kept. The length shows it once no writer is left | None |
| **C3** | A late write replaces an acknowledged upload (H6), or a paused replica does | Prevented: nothing is ever replaced | Kept | None |
| **C4** | A legacy share is interrupted after the deletion, which looks like a plain deletion | Prevented: upload first | Prevented | None |
| **C5** | A deletion with bytes first, which looks like a reservation | Not produced | Not produced | None |
| **C6** | A deleted Send that a rotation brought back | DB-05 | DB-05 | None |
| **C7** | An object that the store lost, which looks like a reservation | Not an interruption. Reported by FIL-04, recovered by FIL-05 | Same | None |
| **C8** | A share that was interrupted between upload and deletion, which looks like two attachments | Both are valid and listed | Same | None |

### Deletion intents, considered and not added

[JOB-05](https://github.com/andrewreid/vaultwarden/pull/51) records an intent with each deletion by a purge job. API deletions could do the same, and its jobs would drain them. It isn't added: Unreferenced already identifies the case. An intent doesn't replace the scan, as a
late write, a standalone server and the time before the upgrade leave objects without one. And it adds two writes to each deletion of a file, and makes the vault API depend on the job schema. The price is that bytes stay longer after a
failure, as [stated](#what-remains-after-a-deletion).

## Errors in HA mode

| Condition | Answer |
| --- | --- |
| The storage fails temporarily: connection, timeout, 5xx, throttling, 409 on publication, full disk. Also if it happens while bytes are removed | 503 with `Retry-After: 5` and `{"error":"temporarily_unavailable"}`. Nothing is recorded about it |
| The database fails at U7 | 503, and the object isn't touched |
| The storage refuses: credentials, permissions, missing bucket | 400, as today |
| The row was deleted during the upload, confirmed by a query that succeeded | 400, or 404 for a Send |
| Something is at the key | 400 |

OpenDAL decides which errors are temporary, and 409 is added to them. No object is read or written inside a transaction.

## Test plan

**`file-recovery`** is a new suite of the fault environment: two replicas in HA mode and one PostgreSQL, on a shared folder and on the S3 stub. They start from a managed release, like those of `cfg-05.test.mjs`.
**`fil-03.test.mjs`** runs in the standalone baseline: one process and SQLite, on a local folder and on the S3 fixture. It pins today's behavior, and the two changes. The `shared-storage` suite keeps running two standalone servers and keeps its hazards.
Each drill ends by classifying row and object, repeating the operation, and repeating the cleanup.

| Drill | Shows | Interrupted by |
| --- | --- | --- |
| `reservation`: before commit, after commit, before the hint, before the event | U1 and U2 | The PostgreSQL proxy cuts or holds the statement |
| `killed while storing`, both types and sizes | U5: nothing at the key, and the same upload is accepted | `SIGSTOP` with a partial staged file, or a held `PUT` or `PART`, then `SIGKILL` |
| `killed after publishing` | U7: Valid, or Mismatch before the correction. Retry refused, deletion complete | Kill with the query at U7 held |
| `storage error`: 500, 403, 409, connection lost after the write | Status, state, nothing staged | Stub, folder permissions |
| `the abort fails too` | Parts stay, the answer is the first error | Stub |
| `a losing publication after an acknowledged one` | C3: paused, killed before and after U6, same and different sizes, `PUT` and `COMPLETE`. Bytes **and** row of the winner stay | `SIGSTOP`, held request, released after the other was acknowledged |
| `the same content twice` | The ETag is the same, and the second is still refused. No request has `If-Match` | – |
| `deleted during an upload`, by attachment, item and Send | H2 | Upload held at U6 |
| `the query at U7 fails` | 503, and the object is still there | Proxy answers with an SQL error, and cuts the connection |
| `the compensating removal fails` | 503 or 400, Unreferenced, then removed twice | Stub answers 500 and 403 to `DELETE` |
| `shared during an upload` | 200, with the new owner and wrapped key, and the same bytes | Upload held at U6 |
| `each deletion path`, before and after commit, and between bytes and hint | Row first. Never a row without bytes | Proxy at `COMMIT`, held `DELETE`, proxy after it |
| `account and organization deletion continue` | The same request completes it | Storage error at one object |
| `bytes first` | C5: a deletion in reversed order, in a test only, fails between the removal of the bytes and the commit. The state is Absent, and the normal deletion and a new upload both work | Unit test with an injected error |
| `a deleted Send comes back` | C6. **Skipped with the reason until DB-05 is merged**, then it has to be refused or stay deleted | Rotation held between its read and its write |
| `legacy share`: refused, and failed at the upload, at the commit of the old row and at its bytes. Edit without delete rights | C4, C8. Runs in both suites | Quota, proxy, stub |
| `startup check` | Starts on both. Refuses a store that ignores the condition for `PUT` or only for completion, and a folder that can't publish. Starts during an outage, answers 503, and recovers | Stub modes |
| `repeated cleanup` | Each leftover removed twice, and by both replicas at once | Concurrent deletions |

Mutants cover the order of steps, the condition, the reactions in the table of U7, and the startup check.

### Not verified by these

- **Real stores.** The stub implements the conditions as AWS documents them. That a store has one winner for two writes at the same moment is only shown by that store. `real-store.sh` runs by hand against SeaweedFS and RustFS, and LAB-01 qualifies the one that is chosen.
- **Network filesystems and Windows.** The suite runs on a local folder of one host, on Linux in CI and on macOS here. They use different primitives, and neither shows what another client of a network filesystem sees.
- **Power failures.** The order of writing and syncing is checked, not that a disk keeps it.
- **MySQL and MariaDB.** HA mode needs PostgreSQL. The standalone drills of this package run on SQLite, and the existing baseline covers the other databases without interruptions.

## Hand-offs

| To | What |
| --- | --- |
| DB-05 | The property under [Rows that return](#rows-that-return), and the skipped drill |
| FIL-04 | Find and report Unreferenced, Mismatch and Absent, then quarantine under [these preconditions](#before-anything-removes-bytes). Skip `.incomplete`, and clean it with open multipart uploads (H4) |
| FIL-05 | Versioned buckets, lost objects, restores |
| AVL-01 | It expects immutable versions for download links. In HA mode a key has one content, once, so a link names one version. Attachments that were replaced in standalone before are the exception |
| AVL-03 | Both replicas use the same storage |
| LAB-01 | Concurrent conditional writes of the chosen store, the lifecycle rule, and `TMP_FOLDER` leftovers. At cutover, the standalone server is stopped before the first replica starts, as it replaces files |

## Changes since the first revision

- The claim that nothing recreates a row was wrong. See [Rows that return](#rows-that-return).
- Attachments are no longer replaced. `If-Match` on an ETag left a gap in which a paused upload replaced an acknowledged one.
- The size is corrected after the publication, by the upload that published.
- The legacy share checks both rights first, gets no quota credit, and its outcome after each step is defined.
- A startup check, and no fallback in HA mode. No sweep by age.
- The read after an upload distinguishes an error from an absent row.
- All of that is HA mode only. Six standalone differences became two.
