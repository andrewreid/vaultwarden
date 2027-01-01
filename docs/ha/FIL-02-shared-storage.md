# FIL-02 · Shared storage across replicas

[FIL-02](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-02-qualify-shared-storage-across-replicas)
establishes which storage two replicas can share for attachments and file Sends, and what an operator has to configure.
It records the behavior of today. No application code changes here. [FIL-01](FIL-01-file-operations.md) describes the
operations on one process, [FND-04](FND-04-fault-environment.md) the two-replica lab.

**In short**

- Both replicas need the same attachments and Sends storage. Folders that are not shared lose acknowledged files, silently.
- S3-compatible object storage and a directory shared on one host passed every check here. A real store is still to be qualified.
- NFS needs the mount option `lookupcache=none`. With the default options a replica answered 404 for 30 seconds for a file
  that the other had acknowledged, and still opened a deleted one.
- The release images are built **without** the `s3` feature. Such an image starts with an `s3://` folder and fails at the first transfer.
- Six [hazards](#hazards-across-replicas) remain for other packages. Two of them damage or mix files on a file system.

## Support matrix

| Storage | Two replicas | Evidence |
| --- | --- | --- |
| Separate local directories | **Not supported.** | `storage that is not shared fails in these ways`. [What goes wrong](#storage-that-is-not-shared) |
| One local directory, both replicas on one host | **Supported**, with the hazards H1, H2, H3 and H5. One host is no protection against losing it. | The whole suite in local mode, in CI |
| NFS with default mount options | **Not supported.** | Ran by hand, [below](#nfs). Fails `reserve on A, upload on B` |
| NFS with `lookupcache=none` | **Conditional.** Qualify it on the intended server and hosts first. Same hazards as a local directory. | Ran by hand: the whole suite passes on two mounts of one NFSv4.2 export, on one host |
| Other shared file systems (SMB, CephFS, GlusterFS) | **Unknown.** They need the [semantics below](#what-a-shared-file-system-has-to-provide). | Not testable here: needs the file system. Run the suite on two mounts of it |
| S3-compatible object storage, binary with the `s3` feature | **Supported** by the application, with the hazards H2, H3, H4 and H6. **Conditional** on the store, see [requirements](#what-an-object-store-has-to-provide). | The whole suite against a loopback stub, in CI |
| S3 with a release image | **Not supported** until the image is built with `s3`. | `fil-02.test.mjs`, in the standalone baseline |

## What to configure

1. Point `ATTACHMENTS_FOLDER` and `SENDS_FOLDER` of every replica at the same storage. For S3 that is the same bucket, prefix and endpoint.
2. Give each replica a `TMP_FOLDER` on its own disk. The default is `DATA_FOLDER/tmp`, so sharing `DATA_FOLDER` shares it too.
   An upload is buffered there in full before it is stored, also with S3. Plan for 525 MB per simultaneous upload.
3. Use the same RSA key and the same origin in `DOMAIN` everywhere. Local download links are signed with the key and name the
   origin as their issuer. Create the key before starting a second replica. **NET-02** owns this.
4. Keep the clocks within 30 seconds of each other. A local link that is issued by a clock further ahead is refused ([auth.rs:134](../../src/auth.rs#L134)).
5. For S3, use an image built with the feature (`DB=sqlite,mysql,postgresql,s3`), and check it:

   ```sh
   # Prints 1 for an image without S3 support, and 0 for one with it
   docker run --rm --entrypoint sh IMAGE -c 'grep -c "S3 support is not enabled" /vaultwarden'
   ```

   `vaultwarden/server:latest` and `:latest-alpine` (1.38.0) both print 1. Their build arguments have no `s3`
   ([Dockerfile.debian:98](../../docker/Dockerfile.debian#L98), [Dockerfile.alpine:90](../../docker/Dockerfile.alpine#L90)).
6. For S3, every **client** has to reach the configured endpoint, as downloads go there directly. An internal host name doesn't work.
   The web vault also needs the endpoint in `ALLOWED_CONNECT_SRC`, which only accepts `https://`
   ([config.rs:1132](../../src/config.rs#L1132), [util.rs:115](../../src/util.rs#L115)), and a CORS rule on the bucket that allows `GET` from `DOMAIN`.
7. For S3, add a lifecycle rule that aborts incomplete multipart uploads (H4). Set `default_storage_class` in the URI if the store doesn't
   know `INTELLIGENT_TIERING`, which is the default ([storage.rs:223](../../src/storage.rs#L223)).
8. The icon cache can be shared or separate. It holds nothing that can't be downloaded again.

## Evidence

[`shared-storage.mjs`](../../tools/fault-environment/shared-storage.mjs) runs in the FND-04 lab: two processes, one PostgreSQL.
It sends each operation to a chosen replica, reads the files as a client would, and compares the acknowledged operations with
what is stored. After killing and restarting both replicas, it compares them again through each.

```sh
tools/fault-environment/run.sh shared-storage
VW_FAULT_STORAGE=s3 tools/fault-environment/run.sh shared-storage
```

The requirements are those of [FND-04](FND-04-fault-environment.md#run-it). On a 6-core VM a run took 26 to 37 seconds on local files
and 18 to 37 seconds with S3, depending on what else ran. CI gains one to one and a half minutes, and no extra build.

| Acceptance criterion | Fixture | Result |
| --- | --- | --- |
| Reserve on A, upload on B, download through each, verify the contents from a client | `reserve on A, upload on B, …` and the reverse. Attachments and Sends, 1 KiB and 6 MiB. Links issued by either replica, read through either | Met |
| Local temporary storage | `standard paths, local scratch space …`: a half-received upload is in the scratch folder of B only, and not in the storage | Met |
| Direct signed download reachability | `reserve on …` and `lifetime and signature …` in S3 mode: the link names the configured endpoint, and the stub recomputes its signature | Met for the application. A real endpoint and browser: LAB-01 |
| Expiry | `lifetime and signature …`: local links on both replicas, and S3 links after 60 and 300 seconds of the stub's clock | Met for the application. Enforcement by a real store: LAB-01 |
| The selected image's S3 feature | `fil-02.test.mjs` for a binary without it, the S3 mode for one with it, and the check above for the published images | Met. **The release images don't have it** |
| Preserve standard local paths | `standard paths, …`: `DATA_FOLDER/attachments/<cipher>/<file>` and `DATA_FOLDER/sends/<send>/<file>`. The standalone baseline is unchanged | Met |

Further drills: a size mismatch, the legacy upload, the access limit and disabling a Send across replicas. Deleting an item, purging an
organization and deleting an account through the other replica. Both purge workers on the same rows. Simultaneous uploads.
Deletion during a download and during an upload. Killing A while it receives and while it stores a file, then retrying on B.

### What the ledger checks

A deletion now has to remove the rows **and** the bytes, for attachments, items, Sends and accounts. An upload has to be there through
both replicas with the right digest, and for an attachment the right size. Each check has a negative control that has to fail: bytes that
were acknowledged and not stored, truncated bytes, other bytes of the same length, bytes that stay after a deletion, and an attachment row that returns.

The S3 stub now verifies signatures (header and presigned) and the lifetime of links, and supports `If-None-Match`, multipart uploads
and `LIST`. It can hold a request before it takes effect. In two modes it lies: `drop` acknowledges writes and `keep` acknowledges deletions, without doing either.

`setup` in the evidence holds the preparations of the drills. It is not compared, as the drills delete much of it again.

### Deliberate mutations

| Mutation | Failing drills |
| --- | --- |
| Replica B on another local directory | 18, starting with `standard paths …` and `reserve on A, upload on B …`. Later ones fail because an earlier one left A stopped |
| The stub answers 200 to each PUT and drops it | 15, starting with `standard paths …` and `reserve on A, upload on B …` |
| A deletion skips the bytes | S3: 8, local: 6. `reserve on …, delete on …`, the cascades, both deletion races and the purge |
| A Send is stored without the condition | S3: `simultaneous uploads of one file Send`, `S3 conditional writes …`, `a write of a killed replica …`. Local: `simultaneous uploads of one file Send` |

## What a shared file system has to provide

OpenDAL writes to the final path, without a temporary file or a rename ([storage.rs:69](../../src/storage.rs#L69)).
So atomic rename is **not** needed today. It will be if FIL-03 chooses staged writes.

| Semantics | Used for | Where |
| --- | --- | --- |
| Exclusive create (`O_CREAT \| O_EXCL`) across hosts | Only one of two uploads of a Send is accepted | [sends.rs:404](../../src/api/core/sends.rs#L404), [util.rs:983](../../src/util.rs#L983) |
| A file is visible to the other host once it is closed, **also if that host has just looked for it** | Grants can precede the upload, so a 404 may already be cached | [web.rs:237](../../src/api/web.rs#L237), [sends.rs:527](../../src/api/core/sends.rs#L527), [sends.rs:384](../../src/api/core/sends.rs#L384) |
| A deletion is visible to the other host | An old link stops working | [attachment.rs:138](../../src/db/models/attachment.rs#L138), [send.rs:298](../../src/db/models/send.rs#L298) |
| `fsync` reaches durable storage. NFS: export with `sync` | An acknowledged upload survives a crash of the server | [util.rs:985](../../src/util.rs#L985), OpenDAL syncs on close |
| Create and list directories, delete them recursively | A folder per item and per Send | [send.rs:298](../../src/db/models/send.rs#L298) |

Locks are not used. Extended attributes are optional. Deleting a file while the other host reads it may cut that download off on NFS. A local file system lets it finish.

### NFS

Two NFSv4.2 mounts of one export on Linux 6.8, with `nosharecache` so that each has its own cache, and delegations off on the server.
Both mounts belong to one NFS client, and with delegations on, the server doesn't recall one that the same client holds. Two hosts don't have that problem.

| Mount options | Result |
| --- | --- |
| Defaults | 7 drills fail. A file that B had looked for before A stored it was missing on B for 30.0 seconds (`acdirmin`). A deleted file could still be opened |
| `lookupcache=none` | The suite passes. The file is there at once, and the deletion is seen |
| `noac,lookupcache=none` | The suite passes, in about 1.4 times the time |

`lookupcache=positive` and `actimeo=0` alone were only tried with delegations on. Both failed, which doesn't tell them apart from the limits of this setup.

To qualify an installation, mount the export on one Linux host twice, as above. Then run the suite, which uses and removes a directory of its own there:

```sh
VW_FAULT_FILES_A=/mnt/files-a VW_FAULT_FILES_B=/mnt/files-b tools/fault-environment/run.sh shared-storage
```

## What an object store has to provide

| Operation | Requirement | If it is missing |
| --- | --- | --- |
| `PUT` and `CompleteMultipartUpload` with `If-None-Match: *` | Checked atomically, 412 if the object exists. **Not every compatible store does.** | Two uploads of one Send are both accepted, and the later one replaces the first |
| `GET`, `HEAD`, `LIST` after a write or a deletion | Strongly consistent | As with the NFS defaults |
| `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` | For files over 5 MiB, in parts of 5 MiB | Larger uploads fail |
| `ListObjectsV2` with a prefix, `DeleteObject` | The credentials need `s3:ListBucket`. **An error is ignored** | A Send is reported as deleted, and its file stays |
| Presigned `GET` (Signature Version 4) | Enforces the lifetime: 60 seconds for an attachment, 300 for a Send | Links stay valid |

Two checks against the actual store, with the AWS CLI. The second `put-object` and the second `complete-multipart-upload` of the same key both have to fail with `PreconditionFailed`:

```sh
aws s3api put-object --bucket BUCKET --key fil02-check --body FILE --if-none-match '*'   # twice
aws s3api complete-multipart-upload --bucket BUCKET --key fil02-check --upload-id ID --multipart-upload file://parts.json --if-none-match '*'
```

## Storage that is not shared

Each of these was acknowledged with a success, and none was reported to anyone:

- A file that was uploaded through A is listed by B, which also grants a link. The download is a 404. A Send uses up an access for it.
- A file that was reserved on A and uploaded through B is missing on A.
- One Send accepts an upload on each replica, and then has two contents. Which one a recipient gets depends on the replica.
- A deletion through B removes the row and reports success. The file stays on A, and nothing refers to it anymore.

S3 folders that differ between the replicas fail in the same ways.

## Hazards across replicas

The suite pins H1 to H6, so the package that fixes one has to change its expectation. None of them needs more than one process, but
a load balancer that retries on another replica, or a replica that is replaced during an upload, makes them more likely.

| | What happens | Storage | Owner |
| --- | --- | --- | --- |
| H1 | Two uploads of the same attachment are both acknowledged, and the file is the start of one and the end of the other | File system | FIL-03 |
| H2 | B deletes an attachment or a Send while A is storing its file. Both succeed, and the object stays without a row | S3 | FIL-03, FIL-04 for what is left |
| H3 | B deletes an attachment while A is about to save its corrected size. Both succeed, and **the deleted attachment is back** ([ciphers.rs:1961](../../src/api/core/ciphers.rs#L1961) inserts if the row is gone) | Both | FIL-03, DB-06 |
| H4 | A replica that is killed during a multipart upload leaves it behind. Nothing aborts it, and it costs storage | S3 | FIL-04, and the operator's lifecycle rule |
| H5 | A replica that is killed while storing leaves a truncated file, which the other serves with 200. An attachment can be uploaded again. A Send can't: `File has already been uploaded.` | File system | FIL-03 |
| H6 | A is killed after it sent an attachment to the store. The client uploads again through B, which is acknowledged. The store then completes the write of A, which replaces it. Harmless if both had the same bytes. A Send is protected by its condition | S3 | FIL-03 |

Found along the way:

| | Owner |
| --- | --- |
| A binary without S3 support accepts `s3://` folders at startup. Reservations succeed, each upload and grant fails. A rolling update to the wrong image does this to one replica | CFG-05 and AVL-03, a check at startup |
| An error while listing or deleting the files of a Send is ignored ([send.rs:298](../../src/db/models/send.rs#L298)), so missing `s3:ListBucket` permission is never noticed | FIL-03, OBS-02 |
| A killed replica leaves its partial uploads in `TMP_FOLDER`. Nothing removes them | LAB-01, empty it before a start |
| Both replicas purge the same Sends and trash. The result is right, and the work and its events are done twice | JOB-04 |
| Two replicas that start together without a key can each create one ([auth.rs:96](../../src/auth.rs#L96)). From the source, not tested | NET-02 |

**For FIL-03.** `atomic_write_dir` of OpenDAL, set at [storage.rs:69](../../src/storage.rs#L69), would fix H1 and H5: a file appears complete or not at all.
It needs a staging directory on the same file system, and for a Send it publishes with `renameat2(RENAME_NOREPLACE)` on Linux.
A file system without support for that flag makes OpenDAL fail the upload. NFS may be one. That wasn't tested, so check Sends on NFS before choosing it. H3 needs an `UPDATE` in place of the insert.
Neither was needed for the criteria of FIL-02.

## Not proven here

| Open | Who |
| --- | --- |
| A real object store: atomic conditions on `PUT` and on completing a multipart upload, consistency, enforced expiry, permissions | Operator, with the checks above. LAB-01 for the reference profile |
| Reaching the endpoint from real clients and the web vault: TLS, CORS, `ALLOWED_CONNECT_SRC` | LAB-01, NET-03 |
| NFS between separate hosts, failover of the NFS server, loss of the network | LAB-01 |
| Durability and required copies (FND-02, file RPO 0). The stub keeps objects in memory, and no test cut the power | LAB-01, FIL-05 |
| The live evidence that [FND-05](FND-05-provider-rules.md) asks for before a replica serves: the same namespace on each, working credentials, the S3 feature and the required copies. The suite shows what goes wrong without it, and nothing checks it at startup | AVL-03 |
| Draining a replica during a transfer, and retries by a proxy | NET-03 |
| Files of 525 MB, and the latency budgets of FND-02 | LAB-01 |
| Attachments through emergency access and the organization admin routes. They share the code that was tested | FIL-03 |
