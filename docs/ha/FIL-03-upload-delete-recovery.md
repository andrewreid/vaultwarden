# FIL-03 Incomplete upload and delete recovery

[FIL-03](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-03-specify-incomplete-upload-and-delete-recovery)
specifies what an interrupted upload or deletion of an attachment or a file Send leaves behind, how that is recognized, and what
repeating the operation does. It builds on [FIL-02](FIL-02-shared-storage.md) and [DB-06](DB-06-compound-mutations.md), and describes
what is implemented.

**In short**

- Rows are committed before the first byte of an upload is at its key, and removed before the first byte of a deletion. With that
  order the row and the object together identify an interrupted operation, as long as [a removed row stays removed](#gates).
- In **HA mode** an object is published once, whole, and only if nothing is at its key. An upload needs the exact size that was
  declared, and never changes or deletes a row that exists. It is acknowledged after a transaction that started after the
  publication has found the row.
- A replica doesn't start on storage that replaces existing objects. See the [startup check](#startup-check).
- **Standalone stays as it is**, with [one difference](#standalone-one-difference).
- **No pending state and no deletion intent is added.** What the records can't tell apart is [listed](#what-the-records-cant-tell).

**HA mode** means that the server runs with a provider selection other than the default (`selection().independent` in
[provider.rs](../../src/provider.rs)), which today is `VW_HA_CONFIG_MODE=managed`. Two servers with default settings that share a
folder are standalone servers here. That was never supported, and the hazards H1 to H6 of FIL-02 remain for them.

The code is in [storage/upload.rs](../../src/storage/upload.rs) (publication and removal), [storage/check.rs](../../src/storage/check.rs)
(startup check), and `confirm_upload` in [attachment.rs](../../src/db/models/attachment.rs) and [send.rs](../../src/db/models/send.rs).

## Invariants

- **I1 Rows first, both ways.** A row is committed before a byte is at its final key. The removal of a row is committed before a
  byte of its object is removed.
- **I2 One publication (HA).** While a row exists, its key receives at most one object, whole.
- **I3 Acknowledgement (HA).** 200 for an upload means that this request published the object, and that a locked read on a verified
  writer found the row afterwards. Only a deletion that first committed the removal of the row removes the object.
- **I4 Removal needs proof.** Bytes at a final key are removed only by the request that committed the removal of their row, by the
  upload that published them under the [rules below](#after-the-publication), by JOB-05's drain for a committed intent and an absent row, and
  later by FIL-04 under its own conditions. Never because an object was listed or wasn't found, and never on an error.
- **I5 Rows don't return and IDs aren't issued again**, see [gates](#gates). No row is created because an object exists.
- **I6 Links.** A link is issued only from a committed row, and ends with its lifetime.
- **I7 Quota (HA).** An upload never changes a stored size. A sum changes only in a reservation, a legacy upload or a deletion.
- **I8 Outages.** No request to the object store inside a transaction. No row changes because a dependency failed. The answer is
  503 with `Retry-After: 5` and `{"error":"temporarily_unavailable"}`.
- **I9** Standalone is unchanged except for the one difference.

## States

A row is the `attachments` row, or the `sends` row with the file ID and size in `data`. The object is what is at
`<cipher>/<attachment>` or `<send>/<file>`. Staged bytes and the objects of the startup check are never at such a key.

| State | Row | Object | Produced by | Resolved by |
| --- | --- | --- | --- | --- |
| **Valid** | Yes | Length equals the size | A completed upload | Nothing to do |
| **Reserved** | Yes | None | A reservation. An upload that failed or was cut before its publication | The upload, a deletion, or the deletion date of the Send |
| **Mismatch** | Yes | Another length | **Never by HA mode.** Standalone: a truncated file | Its deletion removes both. FIL-04 reports it |
| **Unreferenced** | No | Any | A deletion whose bytes stayed. A late publication whose writer died, or couldn't prove or remove it | FIL-04, [under its conditions](#gates) |
| **Gone** | No | None | A completed deletion, or never existed | Nothing to do |
| **Staged** | Any | Unaffected | `.incomplete/*`, an open multipart upload, `.probe/*` | FIL-04 and the [lifecycle rules](#operations). Nothing is swept here |

Valid includes an upload that was published and never acknowledged, since its process died before the answer or the database
couldn't confirm it. That is a complete object with a live row.

### What the records can't tell

| What | Looks like | Why no state is added | Handed to |
| --- | --- | --- | --- |
| An upload under way, a reservation that was given up, an object that the store lost | Reserved, all three | An interruption causes only the first two, and neither needs a repair. Telling the third apart needs a mark of completion in a table that standalone shares | FIL-04 reports a row without an object and **decides nothing from it**. FIL-05 |
| Other bytes of the same length: a store and a database restored from different times, or an attachment that was replaced in standalone before the cutover | Valid | The server stores no hash. A client notices when it decrypts | FIL-05 |
| An item that was moved, shared or rotated during an upload | Valid, with the new owner, name and wrapped key | The ID, the key path and the content key don't change, so there is nothing to detect. Access was decided before the transfer | – |

## Upload

A v2 attachment and a file Send have two requests, **reserve** and **upload**. The legacy attachment upload is one request. The body is in
the `TMP_FOLDER` of the replica before any stage runs.

| # | Stage in HA mode | v2 attachment | Legacy attachment | File Send |
| --- | --- | --- | --- | --- |
| R | Reservation with the quota check | Row, then hint and event | – | Row, then event |
| U0 | The storage has passed its check, or 503 | Both requests | Yes | Both requests |
| U1 | Lookups. An error is an outage, not "not found" | Reservation, item | – | Send, policy, file name and ID |
| U2 | Checks | Transaction with the item locked: write access, **size equals the declared one**, quota. Nothing is written | Transaction: write access, quota, name, key. **The row is inserted with the actual size** | **Size equals the declared one** |
| U3 | Something is at the key: 400 | Yes | The ID is new | Yes, before U2 |
| U4 | Bytes staged | Yes | Yes | Yes |
| U5 | Published if nothing is at the key. On a filesystem both folders are synced | Yes | Yes | Yes |
| U6 | The row is confirmed in a new transaction | Item locked, row read | Same | Send locked, revision of the owner written |
| U7 | Hint, event, answer | 200 | Cipher update, event, 200 | Send create, 200 |

U3 only saves a transfer. Nothing that removes or changes something depends on it.

**Why the exact size.** In standalone an upload corrects the declared size within 1 MiB, and deletes the reservation beyond that. Both are
writes by a request that may lose the key to another one, so the loser could change or delete the row of an acknowledged
upload. Without them the upload of a v2 attachment writes no row at all, and there is nothing to correct after a crash. Nothing official
depends on the leeway:

| Client | Attachment | File Send |
| --- | --- | --- |
| Web, extension, desktop, CLI (`clients` at `28b247ac` and `d1b0353c`) | `fileSize: encData.buffer.byteLength`, and that buffer is sent (`cipher.service.ts`) | `encrypted_file_buffer.len()` (`create_file_send.rs` in the SDK), or the same as for attachments |
| Android `v2026.11.1-bwpm` (`9468d840`, SDK `d9119f7a`) | `CipherManagerImpl.kt:519-560`. The SDK sets `attachment.size = contents.len()` from the encrypted contents (`bitwarden-vault/src/cipher/attachment.rs:145`), and `encrypt_file` writes those to the file that is sent (`attachment_client/mod.rs:107`) | `encryptedFile.length()` (`SendManagerImpl.kt:228`) |
| iOS `v2026.11.0-bwpm` (`fb7e33b4`, SDK `a13b4c4`) | `CipherService.swift:422`, with the same function of the SDK | `data.count` (`SendService.swift:138`) |

All of them roll back or start again with a **new** reservation after an error, and none uploads twice to one. That is why a second upload to the
same reservation can be refused, and why no state records which attempt won.

### The publication

| | Filesystem | S3 |
| --- | --- | --- |
| U4 | A file with a random name in `<folder>/.incomplete` | Parts above 5 MiB |
| U5 | Synced, then `renameat2` with `RENAME_NOREPLACE` on Linux, or a hard link elsewhere. Then the folder of the item and the root folder are synced | `If-None-Match: *` on `PutObject` or `CompleteMultipartUpload` |
| Something is there | 400 `File has already been uploaded.` | 412, the same |
| Conflict | – | 409, with any code: 503, not repeated. AWS requires a new upload after it |
| Interrupted | The staged file stays | The parts stay |

A publication that failed or was refused is aborted once, which removes the staged file or the parts. If that fails too it is logged, and the
answer stays that of the first error. There is no fallback to another way of writing, no retry, and no ETag is used as a condition.

### After the publication

| Publication | The row in U6 | The object | Answer |
| --- | --- | --- | --- |
| Succeeded | **Present**: the transaction committed | Stays | 200 |
| Succeeded | **Failed**: any error, a lock timeout, a writer that isn't available, an ambiguous commit | **Untouched** | 503 |
| Succeeded | **Absent** | Removed | 400 `Attachment doesn't exist`, or 404 for a Send |
| Succeeded | Absent, and the removal fails temporarily or takes more than 30 seconds | Unreferenced, logged | 503 |
| Succeeded | Absent, and the removal is refused | Unreferenced, logged | 400 or 404 |
| Refused, something is there | Not asked | Untouched | 400 |
| Failed, and it isn't a [proven refusal](#failures) | Not asked | Unknown, untouched | 503 |
| Refused for another reason | Not asked | Untouched | 400, as before |

- Only a request whose own publication succeeded may remove the object, and only after Absent. A failure says nothing about what is at the key: another
  upload may be there.
- The transaction takes the lock that every deletion of the row takes, so it sees a deletion that was committed, and a later one removes the
  object itself. A locking read can't run on a standby or in a read-only session, so a demoted writer can't say Absent.
- Absent needs both: no item that the user can lock, **and** no attachment row with this ID. A row without a lockable item is Failed.
- After a 503 that followed a publication the upload may be complete. A retry gets 400, and a client that rolls back deletes the reservation.

### Failures

In HA mode a failed query in U1, U2, U6, in the quota sums, and in the lookup of a deletion is an outage. For the storage, **only an error that
proves a refusal is answered as one. Everything else is an outage**, also if nothing is known about it: 503, and the object stays as it is. What
OpenDAL calls permanent isn't such a proof. It says so for each failure of the final rename, and for most 409. Nor is its
kind: it takes that from the code in the answer if it knows the code, whatever the status is, so a 500 with `PreconditionFailed` looks like a 412. **The HTTP status comes first.** This is the whole table, `Failure` in
[storage/upload.rs](../../src/storage/upload.rs), from what the services of OpenDAL 0.60 for S3 and folders return while they publish:

| OpenDAL reports | From | It means | Answer | Startup check |
| --- | --- | --- | --- | --- |
| Anything with the status 501, whatever its kind and code are | `NotImplemented`: the store doesn't have `If-None-Match` or the operation | Refused | 400 | Incapable |
| Anything with the status 408, 409, 429 or any other 5xx, whatever its kind and code are | `ConditionalRequestConflict`, `OperationAborted`, and also `PreconditionFailed` or `NoSuchBucket` with such a status | The store didn't decide, or an outage | 503 | Unreachable |
| Anything marked temporary | 499, `SlowDown`, `RequestTimeout`, connections, timeouts, most errors of the system | Outage | 503 | Unreachable |
| `ConditionNotMatch`, with the status 412 or from a local folder | `PreconditionFailed`, or the file exists | **Something is at the key** | 400 `File has already been uploaded.` | Incapable, except for the second writer, where it is required |
| `Unsupported` | `EINVAL`, `ENOSYS`, `EOPNOTSUPP` of the conditional rename | Can't be done | 400 | Incapable |
| `PermissionDenied`, `ConfigInvalid`, `NotFound`, `NotADirectory`, `IsADirectory` | 401, 403, 404, `NoSuchBucket`, no S3 in the build, `EACCES`, `ENOENT`, `ENOTDIR`, `EISDIR` | Refused | 400 | Incapable |
| `Unexpected`, with the status 301, 400, 405, 411 or 413 | Another region, or an invalid request | Refused | 400 | Incapable |
| `Unexpected`, caused by an error of the system about the folder: `EXDEV`, `EACCES`, `EEXIST`, `ENOTDIR`, `EISDIR`, `EMLINK`, `ENAMETOOLONG`, `EFBIG`, `EINVAL`, `ENOTSUP` | The final rename, and the folders that OpenDAL creates when it is set up | Refused | 400 | Incapable |
| `Unexpected`, caused by any other error of the system | Full disk, quota, timeout, `EROFS`, `EIO`, `ESTALE` at the final rename | Outage | 503 | Unreachable |
| Any error about the staged file that is left after a hard link | Not on Linux | It **was** published | 503 | Unreachable |
| Anything else | `NoSuchUpload` for a completion, which may have been done, `ChecksumMismatch`, 412 with another code, `PreconditionFailed` with another status, no credentials | Unknown | 503 | Unreachable |

**How a create-only conflict is told from any other 409.** The loser's 400 needs the status 412, or `EEXIST` from a local folder. Only then was the
condition of this request evaluated and found false, so something is at the key. A 409 says that another request was in the way and that the condition was not
decided: the key can be empty, and the same upload can succeed later. With the code `PreconditionFailed` OpenDAL does report it as `ConditionNotMatch`, so the kind alone isn't enough. A 409 is never "already uploaded".

OpenDAL has the status only in the text of its error, in the part that it writes itself before the answer of the store. If that text
changes, only the kind is left, and a 409 or 500 with one of those codes would be a refusal again. Drills 13 and 17 send such answers through the real client, so they fail then. Missing credentials are an outage, since OpenDAL reports the same if the service that issues them can't be reached. Credentials that the
store rejects are a refusal. An item folder that is a mount of its own is `EXDEV`.

A folder that can't be synced, and a file in `TMP_FOLDER` that can't be read, are 503 too. Access helpers that swallow an error can still turn an outage into a refusal, but never into a write or a removal.

### Interrupted uploads (HA mode)

"Killed" includes a lost node. P is the publication, R the confirmation, D the commit of a deletion and X its removal of the bytes.

| Case | Lands in | The same upload again |
| --- | --- | --- |
| Reservation: killed or failed before its commit | Gone | Reserves again |
| Reservation: ambiguous commit | Gone, or Reserved with an ID that the client doesn't have. It is listed and can be deleted | Reserves again |
| Killed in U2 | As before. Legacy: as before, or Reserved without a hint | Accepted |
| Killed in U4 | Reserved, and Staged | Accepted by any replica |
| Killed in U5 with its request to S3 on the way | Reserved, or Valid if it takes effect | Whichever comes second is refused |
| Killed after P, before or after R | Valid. Once R is committed the revision of a Send or a legacy upload is too, so other devices converge. The event of a legacy upload is lost | 400 |
| Two uploads, one is paused before P and the other gets 200 | The other's bytes and row. The paused one gets 400 | 400 |
| The same, but killed, and S3 handles its request later | 412 for the late one. Valid | 400 |
| A wrong size, before, during or after a valid upload | Nothing changes. 400 | Accepted with the right size |
| D before U2 | Gone. 400 or 404 | 400 or 404 |
| D after U2 and before P, the writer lives | P succeeds, R says Absent, the object is removed. Gone | 400 or 404 |
| The same, and the writer is killed before the removal | **Unreferenced** | 400 or 404 |
| P, then D | X removes it, and so may the writer. Gone | 400 or 404 |
| The folder of a Send is removed while its file is staged (filesystem) | The publication fails. Gone | 404 |
| The item is moved, shared or rotated | Valid, with the new owner and key | 400 |
| The account key is rotated during the upload to a Send | Valid, with the new key. 503, [since the session is from before](#drills) | The session has ended. 400 after a new login |
| Two reservations at once near the limit | Both can commit, [L6](#limits-and-hand-offs) | – |

## Deletion

Every path commits the removal of its rows first, in every mode. Checked at `155207ec`:

| Path | Transaction | Bytes | If the bytes can't be removed |
| --- | --- | --- | --- |
| Attachment | Item locked, row, revisions | Object | Hint and event, then the error |
| Item, single and bulk | All items | Each object, continuing after an error | Hints and events, then the first error |
| Personal and organization purge | All items | Same | Hint and event, then the first error |
| Organization deletion | One per item, then the rest | After each | Stops with an error, the organization remains. A repeat continues |
| Account deletion | One per Send and item, then the rest | After each | Stops with an error, the account remains. A repeat continues |
| Send | Send, codes, revision | Folder of the Send | Hint and event, then the error |
| Scheduled purges | One per item, deadline checked again | After each | Logged |
| Upload of a wrong size (standalone only) | Row, revisions | Object or folder | Error |

| Interrupted at | State | The same deletion again | Cleaning up twice |
| --- | --- | --- | --- |
| Before the commit | As before | Accepted | – |
| Ambiguous commit. The bytes aren't touched | As before, or Unreferenced | Accepted, or 400 or 404 | Both succeed |
| After the commit, killed or the storage fails | Unreferenced. Account and organization deletion leave the later items as they were | 400 or 404. Account, organization and purges: accepted | Both succeed |
| After the bytes, before the hint | Gone. Other devices see it with their next sync, as the revision is committed | 400 or 404 | – |
| A power failure after the file was unlinked | The file can return: Unreferenced | 400 or 404 | Both succeed |

An error after the commit says that bytes may remain, not that the item does. In HA mode a temporary one is 503, otherwise 400.

**Bytes first** isn't done by any path. Cut in between, it would leave a row that still offers a file that is lost, in the state Reserved. A drill does it on
purpose, and the normal deletion and a new upload both still work.

**What remains after a deletion** is accepted: the bytes are ciphertext, the server holds no key for them, no link is issued without a row, and a
link from before the deletion ends within 90 seconds (attachment, local), 60 (attachment, S3), 150 (Send, local) or 300 (Send, S3). Its holder could read the file when it was
issued. An intent for each API deletion would cost two writes each time, tie the vault API to the opt-in job schema, and still not cover a late
publication or the time before the upgrade. The purge jobs keep those of JOB-05.

### The legacy share of an attachment

`POST /ciphers/<id>/attachment/<attachment>/share` deletes the old attachment before it stores the new one, so a refused or interrupted upload loses
it. HA mode answers 400 `Sharing an attachment through this request is not supported in high-availability mode.` It reads and writes nothing. No official client
calls it: `clients` and Android declare it without a caller, and iOS doesn't have it. Standalone keeps it as it is.

## Startup check

Nothing else protects an acknowledged upload from a delayed one, so a server in HA mode tries it before it serves. For `ATTACHMENTS_FOLDER`
and then for `SENDS_FOLDER`, with the code that uploads use:

1. Two writers A and B are opened for one key below `.probe/` and written in full, before either is closed. The filesystem writer gives up as
   soon as it finds a file when it is opened, so a second one that starts later would prove nothing about the rename.
2. A is closed and has to succeed. B is closed and has to be refused because something exists.
3. What is stored has to be equal to A. A store could refuse B and replace A nevertheless.
4. On a filesystem the folders have to be synced.
5. Whatever happened, B is aborted and the key is deleted. This is bounded by 30 seconds.

S3 does this twice: with less than 1 KiB, and with more than 5 MiB, since the completion of a multipart upload is an operation of its own. All
of a folder has 60 seconds.

| Verdict | When | At the start | In the background |
| --- | --- | --- | --- |
| **Capable** | All as required. If only the removal in step 5 fails temporarily there is a warning | Serves | Ends |
| **Incapable** | B succeeds, the object isn't A, the operation or the sync isn't supported, or a [proven refusal](#failures), also for the abort, the deletion, and the folders that have to be created | **Exit code 12** | Logged once. **The server keeps running**, reservations and uploads stay 503, and the next start exits |
| **Unreachable** | Any other error, such as a 409 or a disk that is too full to create `.incomplete`, or the time limit | Serves. Reservations and uploads to that folder answer 503. Links, downloads and deletions are not held back. A warning says so, and names missing S3 credentials as a possible cause | Checked again after 15 seconds, then doubling up to 300, with the same warning each time |

A late verdict doesn't stop the server, because that would take the vault down on all replicas at once for something that only uploads need. The verdict of each folder is `file_storage` in
the `ha` object of the admin diagnostics: `verified`, `not verified yet` or `incapable`.

**What it can't show:** that one of two writes at the same moment wins, that all replicas use the same storage, that the folder of an item isn't a mount of its own, and that a store
keeps behaving like this. The first and last are for the qualification in LAB-01 (`qualify-object-store.mjs`), the second for AVL-03.

## Gates

A removal that isn't part of a deletion acts on an absent row. That is only a proof if the row was deleted for good.

| Gate | Says | Shown by |
| --- | --- | --- |
| **G1** [DB-05](https://github.com/andrewreid/vaultwarden/pull/42) is in the build | A key rotation writes only Sends and items that exist and still belong to the account, in the transaction that writes them. Before it, a rotation writes back what it read earlier, and a deleted row returns | Drill 4, which failed before DB-05 was merged and is never skipped |
| **G2** No older writer | No process from before this version can write to the database or the storage. An older one can return rows, write bytes at any time, and replace objects | The [cutover](#operations), and a line in the log of each start. Not enforced: a floor for the version belongs to AVL-03 and OBS-03 |
| **G3** Authoritative history | One fenced writer, and no acknowledged commit is lost. A deletion that is lost with its writer returns the row without its bytes | U6 locks on a verified writer. The rest is the precondition of DB-07 |

They hold for the removal in U6, for the drain of JOB-05, and for FIL-04. FIL-04 also needs a database and a store that the operator declares to match after a restore, and
two passes of listing and reading. The bytes of an API deletion need G3 only, as they follow the request's own commit.

Other paths that save a model that was read earlier can't bring a row back: edits of Sends and items reload them under a lock in the
transaction that saves them, and attachments are read after their item was locked.

## Operations

**Cutover.** Stop every older server and every standalone server first. The upgrade isn't rolling ([DB-03](DB-03-serialized-migrations.md)). Restore the
database and the file storage from the same point in time.

**S3**

- Permissions on both folders: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:ListBucket`, and new for this version **`s3:AbortMultipartUpload`**. Without that the server exits with code
  12. The check needs nothing beyond what uploads need.
- A lifecycle rule that aborts incomplete multipart uploads after a day, as FIL-02 asks for. A process that is killed during an upload leaves its parts.
- **A lifecycle rule that expires objects below `.probe/` in both folders after a day.** They only stay if a server is killed during its check.
- On a versioned bucket, also expire noncurrent versions and remove expired delete markers below `.probe/`, as each check leaves some. A deletion of a file only hides it there: the older version stays for as long as the rules of
  the bucket say.
- Each start writes about 10 MiB and reads 5 MiB for each folder.

**Local folders**

- They are supported in HA mode only if all replicas run on one host and use the same local filesystem. Each start logs that as a warning.
- **The check refuses NFS and CephFS mounts on Linux, and the server exits with code 12** and `conditional publication is not supported by this filesystem`. Their
  kernel clients answer every `renameat2` that has a flag with `EINVAL`: `nfs_rename` in `fs/nfs/dir.c` (v6.12, v6.18 and master) and `ceph_rename` in `fs/ceph/dir.c` (v6.18). There is
  no setting to get around that, as the server could then replace an acknowledged file. *Source read, not run.*
- The SMB client accepts the flag (`fs/smb/client/inode.c`, v6.18; source read, not run), and off Linux a hard link can work on NFS. So such a mount **can pass the check and is still not qualified**.
- The process has to be able to create `.incomplete` and `.probe` in both folders. Files get the group and the default ACL of `.incomplete`, as they are created there. Backups may leave both out.
- Windows isn't supported in HA mode, since folders can't be synced there.

**Exit code 12** always comes with one of these, after `File storage check failed for <setting>:`

| Reason | Look at |
| --- | --- |
| `a second write replaced an existing object` | The store ignores `If-None-Match` on `PutObject` |
| `a second multipart completion replaced an existing object` | The store ignores it on `CompleteMultipartUpload` |
| `conditional publication is not supported by this filesystem` | A network mount, see above |
| `directories cannot be synced` | Permissions, the filesystem, or Windows |
| `the check object could not be written, read back or deleted (permissions or configuration)` | A store that answers 501 to `If-None-Match`, permissions, the bucket, credentials that are rejected, or a build without S3 |

## Compatibility

### Standalone: one difference

| Change | Who sees it | The defect, with one process |
| --- | --- | --- |
| If a single attachment is deleted and its bytes can't be removed, the cipher update is sent and the event logged **before** the error is returned. The error and its status are unchanged | Every database and storage, only after a storage error | The deletion is committed, but other devices aren't told, and the log of the organization doesn't have it. DB-06 fixed the same for items and Sends |

Everything else is as before: writes to the final path, replacing an attachment, the 1 MiB leeway and its correction, the deletion of a reservation on a wrong size, the legacy share, 400 for a storage
that is down, the queries and their number, no startup check and no staging. What that keeps, with one process:

| Kept | Why it is acceptable |
| --- | --- |
| A process that is killed while it writes leaves a truncated file (H5) | Mismatch. An attachment can be uploaded again, a Send has to be deleted |
| An upload that is stored after its row was deleted leaves an object (H2) | Unreferenced |
| Two uploads to one reservation at once mix or replace each other (H1, H6) | Not detectable, and no client does it |
| A refused or interrupted legacy share has deleted the old attachment | Looks like a deletion. No client calls it |

### HA mode

| Change | Visible as |
| --- | --- |
| Exact size for v2 attachments | 400 for any other length, also within 1 MiB |
| A wrong size deletes nothing | 400. The attachment or Send stays reserved |
| Attachments are published once | A second upload to a reservation: 400 `File has already been uploaded.` |
| Staging, synced folders, aborted multipart uploads | `.incomplete/` in both folders, `s3:AbortMultipartUpload` |
| The row is confirmed after storing | 400 or 404 and no file if it was deleted during the upload. 503 if the database can't say |
| The revision for a Send is written with the confirmation | One transaction instead of a statement whose error was only logged |
| [Failures](#failures) of dependencies | 503 instead of 400, 404 or 500 |
| Legacy share | 400 |
| Startup check | Exit code 12, or 503 for reservations and uploads until it passes. `.probe/` |
| The test seeder, only in builds with `unsafe_test_mode`, refuses items with attachments: it writes to the final key whatever is there, and saves a size that nothing has checked | 400 `Attachments can't be seeded in high-availability mode. Upload them instead`. No drill or lab seeds any: the live tests of the SDK run a standalone server |

No migration, setting, dependency or protected file changes.

## Limits and hand-offs

| # | Limit | Bound | To |
| --- | --- | --- | --- |
| L1 | A delayed upload can publish after the deletion of its row. A link from before the deletion can read those bytes | The lifetime of the link, less if the writer lives. They were sent for the same reservation by somebody who could write the item, and are encrypted with the same key. Fencing it needs a tombstone or a winner in SQL for a case that no client causes | AVL-01 |
| L2 | Bytes stay after a deletion that couldn't remove them, and as versions in a versioned bucket | – | FIL-04, FIL-05 |
| L3 | A late publication whose writer died leaves an Unreferenced object | Until FIL-04 | FIL-04 |
| L4 | Reserved can't be told from given up or lost | – | FIL-04 (report only), FIL-05 |
| L5 | Same length and other bytes, after restores that don't match or from before the cutover | – | FIL-05, LAB-01 |
| L6 | Reservations of one owner at the same time, for different items or Sends, can exceed the limit | The sum of those in flight, each up to 525 MB. The same as before on PostgreSQL. Uploads of attachments to an owner who is over the limit are refused until something is deleted | LAB-01 measures it |
| L7 | After a 503 that followed a publication the upload may be complete, and a retry gets 400 | One reservation | NET-03 |
| L8 | Staged files, parts, objects of the check and files in `TMP_FOLDER` stay after a kill. So does a staged file of the check that the system only creates after the time limit | Lifecycle rules | FIL-04 (skips `.incomplete/` and `.probe/` as keys, and cleans them), LAB-01 |
| L9 | The [startup check](#startup-check) isn't a qualification | – | LAB-01, AVL-03 |
| L10 | The legacy share is refused in HA mode, and can lose the old attachment in standalone | No official caller | Upstream, if one appears |
| L11 | A process that dies between a commit and its hint or event loses them. Hints are recovered from the revision, events aren't | As before | BUS-05, OBS-02 |
| L12 | A deletion doesn't sync its folder, so a file can return after a power failure | Unreferenced | FIL-04 |
| L13 | A store that is found incapable after the start leaves the server running without uploads | Until the restart | AVL-03 |
| L14 | G2 is a procedure | – | AVL-03, OBS-03 |
| L15 | A failed legacy upload leaves its row, as before | Listed after the next sync, and can be deleted | – |
| L16 | That a published file survives a loss of power is implemented, with a synced file and synced folders, and **not verified here** | What the disk and the filesystem promise | **LAB-01** |

## Refinements of the design

The design was ruled on before it was implemented. These points are stated differently here, each with the reason:

1. **The keys of the check are drawn for each run**, not once for each process. A run that timed out can have a write on its way. If it took effect during the next
   run with the same key, it would condemn a store that is capable.
2. **Absent needs that there is no attachment row, in addition to no item that can be locked.** The lock also finds nothing for an item that now belongs to another user. If the row still names it, that is Failed: removing the file would lose it.
3. **That both writers of the check are open before the first is closed is asserted on the filesystem only**: two staged files, and nothing at the key. An S3 writer sends nothing before it is closed, not even the start of a multipart
   upload of this size, so its requests can't show it. They don't need to either, as S3 evaluates the condition when it handles the last one.
4. **A failure is a refusal only if that is proven**, not whenever OpenDAL doesn't mark it as temporary. That also moves missing credentials and a transient error of the folder sync in the startup check from Incapable
   to Unreachable.

## Drills

[file-recovery.mjs](../../tools/fault-environment/file-recovery.mjs) runs two managed replicas on one PostgreSQL, each with a proxy to the database that interrupts a chosen statement, on a shared local folder and on the S3
stub. [file-recovery-startup.mjs](../../tools/fault-environment/file-recovery-startup.mjs) is its part for the startup check. [fil-03.test.mjs](../../tools/standalone-baseline/fil-03.test.mjs) runs a standalone server with SQLite on both storages. The numbers are in the names of
the tests. Each ends by classifying row and object, and by repeating the operation and the cleanup.

```bash
tools/fault-environment/run.sh file-recovery
VW_FAULT_STORAGE=s3 tools/fault-environment/run.sh file-recovery
node --test tools/standalone-baseline/fil-03.test.mjs
VW_BASELINE_FILE_STORAGE=s3 node --test tools/standalone-baseline/fil-03.test.mjs
```

| # | Drill | Fault |
| --- | --- | --- |
| 1 | The confirmation fails: 503, the object and the row stay | Statement fails, connection is cut before it, before and after the commit, and another session holds the lock for 7 seconds |
| 2 | The file of an upload to a deleted row can't be removed: 503 or the refusal, Unreferenced | Folder permissions, 500 and 403 for the `DELETE` |
| 3 | The parts of a failed upload can't be removed: the answer is that of the part | 500 and 403, each for the part and the abort |
| 4 | A Send and an item that are deleted during a key rotation stay deleted, also during an upload. If the rotation was first the deletion is refused, and succeeds when it is repeated | The rotation is held before it locks anything, where the deletion is committed first, and at its first write, where the deletion waits and then gets 409 |
| 5 | An upload that publishes after another was acknowledged changes nothing | `SIGSTOP` with a partial staged file, or the request held at S3. Continued, and killed |
| 6 | A wrong size changes nothing: 1 byte less, 1 more, and 2 MiB more | Held at its lookup until a valid upload is acknowledged |
| 7 | A publication after the deletion: removed, or Unreferenced if the writer is killed. The older link reads it in between, and expires | Deletion while the upload is held |
| 8 | The quota: uploads change no sum, and two reservations at once exceed it (L6) | Both held at their insertion |
| 9 | The legacy share: refused in HA mode, also twice at once. Standalone as before | – |
| 10 | An upload killed after its checks, before and after the commit of the confirmation | `SIGKILL` at the statement |
| 11 | Each deletion cut at its commit, killed before and after its bytes, and with bytes that can't be removed | Proxy, `DELETE` held, 500, 403, folder permissions |
| 12 | Bytes first, on purpose. No path asks S3 to delete before its commit | Bytes removed by the test, then the commit is cut |
| 13 | The startup check | Eight stores that aren't capable, folders that can't be written, outages with 500 and 409, each also with a code that OpenDAL takes for final, and a kill during the check |
| 14 | Each leftover is removed twice, and by several at once | – |
| 15 | The row is deleted during the upload, by attachment, item, purge and Send deletion | Upload held before its publication |
| 16 | The item is moved, shared or rotated during the upload. Nothing is removed if the uploader can't lock it any more | Same, and the owner changed in SQL |
| 17 | Each dependency in turn: 503 with its header and body, and no row changes. 400 for a refusal | Proxy, and 403, 409, 500 and 501 from S3, 409 and 500 also with the codes `PreconditionFailed` and `NoSuchBucket` |
| 18 | Standalone is unchanged: requests to S3, sizes, replacement, hints | None. The build before this change and this one also sent the same SQL to PostgreSQL and the same requests to S3 for 27 uploads, reservations, shares and deletions |
| 19 | S3 handles a request after its process died: refused if something is there, Unreferenced after a deletion | Request released after the kill |

**The second point of drill 4.** At its first write the rotation has its locks, so the deletion waits for it. It is then refused with 409 `The account was changed by another
request. Sync and try again.`, as the rotation has ended the session that sent it. That is accepted on the condition that the refusal leaves the row, as the rotation wrote it, and the bytes untouched, which the drill asserts.
Nothing was acknowledged, and the same deletion succeeds after a new login.

**An upload to a Send during a rotation.** Its confirmation revises the owner's account, and DB-05 refuses that to a request that authenticated before the keys were replaced. So U6 is Failed: 503, and the file
stays. The Send is complete, has the new key and is listed after the next sync, but the client isn't told. The confirmation of an attachment only reads, and answers 200. Drill 4 asserts both.

Unit tests in `src/storage` cover each row of the [table of failures](#failures), for the answer and for the startup check, a check that its time limit ends while it writes, a folder that can't be set up, and
an upload whose folder can't be synced. That a full disk keeps the server running was also tried once by hand, with a volume of 2 MiB that had no room for `.incomplete`.

**Not verified by these**

- The S3 stub implements the condition as AWS documents it. What a store does with two writes at the same moment, its 409, versioned buckets and lifecycle rules need a real one: `qualify-object-store.mjs`, `real-store.sh`, LAB-01.
- Interruptions on MySQL, MariaDB or a standalone PostgreSQL. The baseline covers those without faults.
- Network filesystems and Windows.
- **Durability after a loss of power.** The tests show that an upload isn't acknowledged if its folders can't be synced, not that a disk keeps what was synced. This is handed to **LAB-01**.
- A failover of the writer during an upload, which needs the lab of DB-07. Files of 525 MB, uploads of more than two parts, and clocks that differ.
- The Android and iOS clients were read, not run.
- The drain of JOB-05 together with an upload, as the replicas here run their jobs locally. By reading: it removes a file only if its intent was committed with the removal of the row, and the row is absent in
  the same check. A rotation can't bring that row back, and its ID isn't issued again. An upload that publishes after the drain finds its row absent and removes its own file, and if both remove it, both succeed. The drain itself is tested in `job-05.test.mjs`.
