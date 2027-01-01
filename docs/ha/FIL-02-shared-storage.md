# FIL-02 · Shared storage across replicas

[FIL-02](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-02-qualify-shared-storage-across-replicas)
establishes which storage two replicas can share for attachments and file Sends, and what an operator has to configure.
It records the behavior of today. No application code changes here. [FIL-01](FIL-01-file-operations.md) describes the
operations on one process, [FND-04](FND-04-fault-environment.md) the two-replica lab.

**In short**

- Both replicas need the same attachments and Sends storage. Folders that are not shared lose acknowledged files, silently.
- Transfers across two replicas work on a directory shared on one host, and on an S3-compatible store, including a real SeaweedFS.
  **Neither is supported for high availability yet.** Six [hazards](#hazards-across-replicas) are open, and two of them damage
  or mix files that were acknowledged.
- NFS with its default options doesn't work. A replica answered 404 for 30 seconds for a file that the other had acknowledged,
  and still opened a deleted one. `lookupcache=none` is the configuration that passed the manual setup.
- The release images are built **without** the `s3` feature. Such an image starts with an `s3://` folder and fails at the first transfer.
- The store of a deployment has to be qualified from its own network, with [a script](#qualify-the-store-of-a-deployment).

## Support matrix

What was observed, not what is supported:

| Storage | Observed with two replicas | Evidence |
| --- | --- | --- |
| Separate local directories | **Fails.** Acknowledged files are missing on the other replica | `storage that is not shared fails in these ways`. [What goes wrong](#storage-that-is-not-shared) |
| Single host, one directory | Transfers work. **Hazards H1, H2, H3 and H5 are open.** One copy, on one host | The whole suite in local mode, in CI |
| NFS with default mount options | **Fails.** Stale lookups on the other replica | Ran by hand, [below](#nfs) |
| NFS with `lookupcache=none` | Transfers worked in a manual setup on one host. The hazards of a directory are open | Ran by hand, [below](#nfs). Not qualified |
| Other shared file systems (SMB, CephFS, GlusterFS) | Unknown. They need the [semantics below](#what-a-shared-file-system-has-to-provide) | Not testable here: needs the file system. Run the suite on two mounts of it |
| S3-compatible, loopback, binary with the `s3` feature | Transfers work. **Hazards H2, H3, H4 and H6 are open.** One copy, on one host | The whole suite on a stub, in CI, and [on SeaweedFS 4.60 and RustFS 1.1.0](#on-a-real-s3-server), by hand |
| S3 with a release image | **Fails** at the first transfer, until the image is built with `s3` | `fil-02.test.mjs`, in the standalone baseline |

**Supported** is reserved for a named profile of [FND-02](FND-02-service-objectives.md). It needs all of these:

| Package | Has to deliver |
| --- | --- |
| FIL-03, with DB-06 for H3 | Close H1, H2, H3, H5 and H6, so that the exact acknowledged version is what is stored |
| FIL-04 | Close H4, and find and resolve what the others have left behind |
| FIL-05 and LAB-01 | The required durable copies, recovery, and the [qualification](#qualify-the-store-of-a-deployment) of the chosen store or file system |
| NET-02 and AVL-03 | One key and origin on all replicas, and a check of the storage before a replica serves |

## What to configure

1. Point `ATTACHMENTS_FOLDER` and `SENDS_FOLDER` of every replica at the same storage. For S3 that is the same bucket, prefix and endpoint.
2. Give each replica a `TMP_FOLDER` on its own disk. The default is `DATA_FOLDER/tmp`, so sharing `DATA_FOLDER` shares it too.
   The suite refuses such a setup.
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
   ([config.rs:1088](../../src/config.rs#L1088), [util.rs:115](../../src/util.rs#L115)), and a CORS rule on the bucket that allows `GET` from `DOMAIN`.
7. Use the same limits everywhere: `USER_ATTACHMENT_LIMIT`, `ORG_ATTACHMENT_LIMIT` and `USER_SEND_LIMIT`. The use is counted in the shared
   database, and the limit is that of the replica that handles the request. For an attachment that happens twice, when it is reserved and when it is
   uploaded ([ciphers.rs:1866](../../src/api/core/ciphers.rs#L1866), [:1936](../../src/api/core/ciphers.rs#L1936)), and for a Send when it is reserved ([sends.rs:281](../../src/api/core/sends.rs#L281)). **CFG-05** owns this.
8. For S3, add a lifecycle rule that aborts incomplete multipart uploads (H4). Set `default_storage_class` in the URI if the store doesn't
   know `INTELLIGENT_TIERING`, which is the default ([storage.rs:223](../../src/storage.rs#L223)). RustFS refuses each upload until it is set to `STANDARD`.
9. The icon cache can be shared or separate. It holds nothing that can't be downloaded again.

## Evidence

[`shared-storage.mjs`](../../tools/fault-environment/shared-storage.mjs) runs in the FND-04 lab: two processes, one PostgreSQL.
It sends each operation to a chosen replica, reads the files as a client would, and compares the acknowledged operations with
what is stored. After killing and restarting both replicas, it compares them again through each.

```sh
tools/fault-environment/run.sh shared-storage
VW_FAULT_STORAGE=s3 tools/fault-environment/run.sh shared-storage
```

The requirements are those of [FND-04](FND-04-fault-environment.md#run-it). A run takes 25 to 40 seconds, and CI gains about a minute for both.

| Acceptance criterion | Fixture | Result |
| --- | --- | --- |
| Reserve on A, upload on B, download through each, verify the contents from a client | `reserve on A, upload on B, …` and the reverse. Attachments and Sends, 1 KiB and 6 MiB. Links issued by either replica, read through either | Met |
| Local temporary storage | `standard paths, local scratch space …`: a half-received upload is in the scratch folder of B only, and not in the storage | Met |
| Direct signed download reachability | `reserve on …` and `links that name the real server itself`: a client follows the link as it was issued, to the server that it names | **Partly met:** lab-verified against SeaweedFS 4.60 over loopback HTTP. Deployment qualification is owned by LAB-01 and NET-03 |
| Expiry | `lifetime and signature …`: local links on both replicas, and `X-Amz-Expires` of exactly 60 and 300 seconds. `the real server refuses expired links` | **Partly met:** lab-verified against SeaweedFS 4.60. Deployment qualification is owned by LAB-01 and NET-03 |
| The selected image's S3 feature | `fil-02.test.mjs` for a binary without it, the S3 mode for one with it, and the check above for the published images | Met. **The release images don't have it** |
| Preserve standard local paths | `standard paths, …`: `DATA_FOLDER/attachments/<cipher>/<file>` and `DATA_FOLDER/sends/<send>/<file>`. The standalone baseline is unchanged | Met |

Further drills: a size mismatch, the legacy upload, the access limit and disabling a Send across replicas. Deleting an item, purging an
organization and deleting an account through the other replica. The purge with the workers of both replicas running. Simultaneous uploads.
Deletion during a download and during an upload. Killing A while it receives and while it stores a file, then retrying on B.

### What is checked

A deletion has to remove the rows **and** the bytes, for attachments, items, organizations, Sends, accounts and the purge. Links that
worked before it have to answer 404 on both replicas, no new link may be granted, and the storage may neither return nor list the file.
An upload has to be there through both replicas with the right digest, and for an attachment the right size. After a race, the bytes of
the winner are compared again through each replica, also after the final restart. Each hazard asserts the exact rows and bytes next to
what the ledger says.

Each check has a negative control that has to fail: bytes that were acknowledged and not stored, truncated bytes, other bytes of the same
length, bytes that stay after a deletion, and an attachment row that returns.

The scratch folders are resolved and have to be outside of everything that is shared. A name that begins with `..`, such as `..tmp-A`, doesn't lead out of a folder. With two mounts, they also have to be on another
file system, and the two mounts have to differ. A local write is interrupted with a signal, which can come too late. The suite notices that,
checks that the upload succeeded, and tries again with a new file. After five attempts it reports the run as inconclusive.

Two drills prove less than one could think. The purge shows that both replicas end in the same state and that both schedulers run. It doesn't
show which one did the work, or that it was done once. The icon drill shows that both serve an icon from a common cache, and that
neither fails without it. It doesn't test a separate cache on B.

The S3 stub verifies signatures and the lifetime of links to the millisecond, checks the ETag, the order and the size of parts, and supports
conditional writes, multipart uploads and `LIST`. If an object is deleted while a conditional write for it is on its way, it answers 409 as AWS
documents, or lets the write in as other stores do. It can hold a request before it takes effect. In three modes it lies, as negative controls:
it drops writes, keeps deleted objects or ignores conditions.

`setup` in the evidence holds the preparations of the drills. It is not compared, as the drills delete much of it again.

### On a real S3 server

With one command, the same drills run on a server that was written by others and decides about signatures, expiry, conditions and multipart uploads
by itself. The stub then only passes requests on, unchanged, and injects the faults: it holds, loses or falsifies single requests.

```sh
# On macOS, with Apple's runtime: VW_CONTAINER_RUNTIME=container, and VW_BASELINE_BIN for a binary with postgresql,s3
tools/fault-environment/real-store.sh
```

It is not part of CI. It takes five and a half minutes, as it follows a link for a Send until it expires, and it depends on a third-party image.
The runner removes its container, and the images that were not there before, also after a signal. `VW_KEEP_IMAGES=1` keeps them. If only the cleanup fails, it exits with 1.
`VW_FAULT_S3_UPSTREAM` takes the `s3://` folder of any other server that accepts requests for a foreign `Host` header. Its bucket has to be disposable and unversioned, as [below](#qualify-the-store-of-a-deployment).

Observed on 2027-01-01 (UTC), on macOS arm64 with the server in a Linux VM:

| | SeaweedFS 4.60 | RustFS 1.1.0 |
| --- | --- | --- |
| The suite | Passes, 22 drills | Passes, 22 drills |
| Link for an attachment, `X-Amz-Expires=60` | Last accepted 59.9 s after it was signed, refused after 60.1 s with 403 `AccessDenied` | Last accepted after 59.9 s, refused after 60.1 s with 403 `AccessDenied` |
| Link for a Send, `X-Amz-Expires=300` | Last accepted after 299.9 s, refused after 300.2 s with 403 `AccessDenied` | Last accepted after 299.9 s, refused after 300.1 s with 403 `AccessDenied` |
| Another object, a longer lifetime, another signature, none, a wrong secret | 403 each | 403 each |
| Conditional `PUT` and `CompleteMultipartUpload` on an existing object | 412 `PreconditionFailed` | 412 `PreconditionFailed` |
| 4 simultaneous conditional writes, 10 times | One 200 and three 412 each time | One 200 and three 412 each time |
| Conditional writes at the same time as a deletion, 30 of each kind | 200 or 412, never 409. After a 200 the new object was there, after a 412 none | The same |
| A conditional write that arrives after the deletion | 200. The Send is gone and its file stays: H2 | The same |
| A wrong part ETag, a wrong order of parts | 400 `InvalidPart`, `InvalidPartOrder` | 400 `InvalidPart`, `InvalidPartOrder` |
| The default storage class `INTELLIGENT_TIERING` | Accepted | **400 `InvalidStorageClass`.** The runs used `STANDARD` |

Vaultwarden reports a 409 of the store to the client as a failed upload, as OpenDAL doesn't retry it.

### Deliberate mutations

| Mutation | Failing drills |
| --- | --- |
| Scratch folders moved below the shared `DATA_FOLDER`, behind links with the old names, or there as `..tmp-A` and `..tmp-B` | `standard paths …` |
| The stub still answers a `GET` for a deleted object | 8: `reserve on …, delete on …`, the cascades, the purge and others |
| The stub answers an `UploadPart` with another ETag | 11: each that uploads more than 5 MiB, and what depends on it |
| The bytes of the loser replace those of the winner after a race for an attachment | `acknowledged files are present and intact after both replicas restart` |
| Replica B on another local directory | 17, starting with `standard paths …` and `reserve on A, upload on B …`. Some fail because an earlier one left a replica stopped |
| The stub acknowledges each write and drops it | 19, starting with the same |
| The stub acknowledges each deletion and keeps the object | 8: `reserve on …, delete on …`, the cascades, the purge and others |
| The stub ignores `If-None-Match` | 5: both races for a Send, the deletion during a conditional write, the late write and the qualification |

Mutations of the server itself, a deletion that skips the bytes and a Send stored without its condition, were run on the first version of the suite. Both failed it, on local files and on S3.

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

This was run by hand with the first version of the suite (37c61ad7), on one Linux 6.8 host, and isn't repeated in CI. Later checks, such as the one for the mounts, haven't run on NFS.
It is a manual setup that passed or failed, and no qualification of NFS.

```sh
# /etc/exports: /srv/files 127.0.0.1(rw,sync,no_subtree_check,all_squash,anonuid=501,anongid=1000,fsid=7)
sysctl -w fs.leases-enable=0 && systemctl restart nfs-server   # no delegations, see below
mount -t nfs4 -o vers=4.2,nosharecache,hard 127.0.0.1:/srv/files /mnt/files-a                    # defaults
mount -t nfs4 -o vers=4.2,nosharecache,hard,lookupcache=none 127.0.0.1:/srv/files /mnt/files-a   # and the same for files-b
VW_FAULT_FILES_A=/mnt/files-a VW_FAULT_FILES_B=/mnt/files-b tools/fault-environment/run.sh shared-storage
```

`nosharecache` gives each mount its own cache. Both belong to one NFS client, and with delegations on, the server doesn't recall one that
the same client holds. Two hosts don't have that problem.

| Added mount options | Result |
| --- | --- |
| None | 7 drills fail, as acknowledged files are missing on the other mount and deleted ones can still be opened |
| `lookupcache=none` | The suite passed |
| `noac,lookupcache=none` | The suite passed, in about 1.4 times the time |

`lookupcache=positive` and `actimeo=0` alone were only tried with delegations on. Both failed, which doesn't tell them apart from the limits of this setup.

The suite reads at once and doesn't measure how long a file is missing. That was a separate measurement, with the two mounts above:

```sh
python3 - /mnt/files-a /mnt/files-b <<'P'
import os, sys, time
a, b = (f"{mount}/probe" for mount in sys.argv[1:])
os.makedirs(a); os.listdir(b); os.path.exists(f"{b}/f")      # B has looked for the file, as for a grant before the upload
with open(f"{a}/f", "w") as f: f.write("x"); f.flush(); os.fsync(f.fileno())
start = time.time()
while time.time() - start < 75:
    try: open(f"{b}/f").close(); break
    except FileNotFoundError: time.sleep(.05)
print("appeared after %.1f s" % (time.time() - start))
os.unlink(f"{a}/f")
try: open(f"{b}/f").close(); print("deleted file still opened")
except OSError as e: print("after the deletion:", e.strerror)
P
```

| Added mount options | Output |
| --- | --- |
| None | `appeared after 30.0 s`, the default of `acdirmin`, and `deleted file still opened` |
| `lookupcache=none` | `appeared after 0.0 s` and `after the deletion: No such file or directory` |

## What an object store has to provide

| Operation | Requirement | If it is missing |
| --- | --- | --- |
| `PUT` and `CompleteMultipartUpload` with `If-None-Match: *` | Checked atomically, 412 if the object exists. 409 is fine if it is deleted meanwhile. **Not every compatible store does this.** | Two uploads of one Send are both accepted, and the later one replaces the first |
| `GET`, `HEAD`, `LIST` after a write or a deletion | Strongly consistent | As with the NFS defaults |
| `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` | For files over 5 MiB, in parts of 5 MiB | Larger uploads fail |
| `ListObjectsV2` with a prefix, `DeleteObject` | The credentials need `s3:ListBucket`. **An error is ignored** | A Send is reported as deleted, and its file stays |
| Presigned `GET` (Signature Version 4) | Enforces the lifetime: 60 seconds for an attachment, 300 for a Send | Links stay valid |

### Qualify the store of a deployment

LAB-01, or the operator, runs this once for the chosen store, and again after a change of its version, provider, endpoint or configuration.
No result of this page replaces it.

**1. The store, by script.** It needs a **disposable bucket that never had versioning**, with the provider, region, storage class, credentials policy
and CORS rule of the deployment, and nothing else in it. In a versioned bucket each deletion would keep the bytes and add a marker, so the script
refuses one before it writes anything, also if versioning is suspended. It also refuses if it can't tell, so the credentials need
`s3:GetBucketVersioning`, next to what Vaultwarden needs. If the bucket of the deployment is to be versioned, what that means for deletion and recovery is a question for FIL-05, and not covered here.

The script takes the folder setting of the replicas, with the disposable bucket in it, and credentials from there or from `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. It needs Node.js 24. Run it in the network of the **clients**, and once more in that of the replicas.

```sh
ATTACHMENTS_FOLDER='s3://bucket/attachments?region=…' VW_DOMAIN=https://vault.example.com \
  node tools/fault-environment/qualify-object-store.mjs
```

It prints a line for each check. The exit status is 0 if all passed, 1 if a check or the cleanup failed, 2 if it refused to start, and 130 or 143 after a signal.
**Pass:** the status is 0, and the last line says `Store: passed.` and nothing of checks that were not run.

| Checks | Pass if |
| --- | --- |
| `read-after-write` | `GET`, `HEAD` and `LIST` agree with each write, overwrite and deletion at once, for 20 objects. `HEAD` has to succeed, with the right length, and `LIST` has to name only what is below the prefix |
| `storage-class` | The configured class, or `INTELLIGENT_TIERING`, is accepted |
| `conditional-put`, `…-race`, `conditional-multipart-race` | One of several simultaneous writes is accepted, the others get 412 or 409, and the accepted one is stored |
| `conditional-…-during-delete` | After a 200 the new object is there, after a 409 or 412 none is |
| `multipart` | 6 MiB in two parts are complete, and a wrong ETag or order is refused |
| `signatures`, `lifetimes` | Altered and unsigned links are refused. Links of 60 and 300 seconds work 10 seconds before they expire, and are refused 2 seconds after |
| `https-endpoint` | The endpoint is HTTPS, and a link works with the certificates that this client trusts |
| `bucket-cors` | A `GET` from the origin of `VW_DOMAIN` returns 200 and the bytes of the file, without a redirect, and allows that origin to read them |
| `web-vault-csp` | The web vault answers 200, and **each** enforcing Content-Security-Policy that arrives allows the links, by `connect-src` or else `default-src`. A proxy that adds a second policy can forbid what the first allows |
| `cleanup` | Each object and multipart upload that the run created is gone. It deletes by its own record and never by what the store lists, waits for requests in flight, and also runs after a failure, SIGINT and SIGTERM. After a SIGKILL, remove the folder `fil-02-…` by hand |

`node --test tools/fault-environment/qualify-object-store.test.mjs` holds the negative controls of the script, and runs in CI: a store that ignores the prefix, has no `HEAD`, keeps deleted
files or has versioning, cross-origin answers that are refused, redirected or other bytes, a second policy that forbids, and signals while requests are in flight.

**2. What a script can't see.** Record for each: the date, the version and the result.

| Step | Pass if |
| --- | --- |
| Put a 6 MiB attachment and a file Send in through the web vault on one replica, with the other drained. Swap them, and download both with the web vault, the browser extension and a mobile client, outside of the operator's network | Each file opens with the right content, and the browser console shows no CORS or CSP error |
| Open a downloaded link again after 65 seconds, and that of a Send after 305 seconds | 403 from the store |
| Read the documentation of the provider on consistency and conditional writes, for this region and replication mode | It promises strong read-after-write consistency, for `LIST` as well, and atomic `If-None-Match` on both operations |
| Stop one node or zone of the store during uploads, for each fault that the profile has to survive. Then compare every acknowledged upload | No acknowledged file is missing or differs (FND-02, file RPO 0), and the store reports the required copies |
| List the incomplete multipart uploads a day after an upload was killed | The lifecycle rule has removed them |
| Ask the store for a file with the credentials of the replicas removed or rotated | The old credentials and the links signed with them are refused, within the time that FIL-05 sets |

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
| H2 | B deletes an attachment or a Send while A is storing its file. Both succeed, and the object stays without a row. The condition of a Send doesn't prevent it, unless the store answers 409 as AWS documents, and then only if there was an object to delete | S3 | FIL-03, FIL-04 for what is left |
| H3 | B deletes an attachment while A is about to save its corrected size. Both succeed, and **the deleted attachment is back** ([ciphers.rs:1961](../../src/api/core/ciphers.rs#L1961) inserts if the row is gone) | Both | FIL-03, DB-06 |
| H4 | A replica that is killed during a multipart upload leaves it behind. Nothing aborts it, and it costs storage | S3 | FIL-04, and the operator's lifecycle rule |
| H5 | A replica that is killed while storing leaves a truncated file, which the other serves with 200. **Links that were issued before the upload read the incomplete file already during any write.** An attachment can be uploaded again, which overwrites it. A Send can't, as it only checks whether a file exists: `File has already been uploaded.` | File system | FIL-03 |
| H6 | A is killed after it sent an attachment to the store. The client uploads again through B, which is acknowledged. The store then completes the write of A, which replaces it. Harmless if both had the same bytes. A Send is protected by its condition | S3 | FIL-03 |

Found along the way:

| | Owner |
| --- | --- |
| A binary without S3 support accepts `s3://` folders at startup. Reservations succeed, each upload and grant fails. A rolling update to the wrong image does this to one replica | CFG-05 and AVL-03, a check at startup |
| An error while listing or deleting the files of a Send is ignored ([send.rs:298](../../src/db/models/send.rs#L298)), so missing `s3:ListBucket` permission is never noticed | FIL-03, OBS-02 |
| A killed replica leaves its partial uploads in `TMP_FOLDER`. Nothing removes them | LAB-01, empty it before a start |
| Both replicas run the purge for the same Sends and trash. The end state is right. Whether work or events are done twice was not tested | JOB-04 |
| Limits for attachments and Sends are those of the replica that handles a request, while the use is counted for all. With different limits, one replica can accept the reservation of an attachment and the other refuse its upload. From the source, not tested | CFG-05 |
| Two replicas that start together without a key can each create one ([auth.rs:96](../../src/auth.rs#L96)). From the source, not tested | NET-02 |

**For FIL-03.**

- `atomic_write_dir` of OpenDAL, set at [storage.rs:69](../../src/storage.rs#L69), would fix H1 and H5, also for links that were issued before the upload: a file appears complete or not at all.
  It needs a staging directory on the same file system, and for a Send it publishes with `renameat2(RENAME_NOREPLACE)` on Linux.
  A file system without support for that flag makes OpenDAL fail the upload. NFS may be one. That wasn't tested, so check Sends on NFS before choosing it.
- A retry differs by type. That of an attachment overwrites what is there, and that of a Send is refused because something is there ([sends.rs:384](../../src/api/core/sends.rs#L384)). A fix has to tell a truncated file from a complete one.
- H3 needs more than an `UPDATE` in place of the insert. The upload has to check that it changed a live reservation, and fail if it didn't. It also has to coordinate its end with a deletion,
  or the bytes that it stores afterwards are orphans as in H2.

None of this was needed for the criteria of FIL-02.

## Not proven here

| Open | Who |
| --- | --- |
| The store of a deployment: its conditions, consistency, expiry and permissions, and reaching it over HTTPS from real clients and the web vault, with CORS and `ALLOWED_CONNECT_SRC` | LAB-01 and NET-03, with the [procedure above](#qualify-the-store-of-a-deployment) |
| NFS between separate hosts, failover of the NFS server, loss of the network | LAB-01 |
| Durability and required copies (FND-02, file RPO 0). The stub and both real servers keep one copy on one host, and no test cut the power | LAB-01, FIL-05 |
| The live evidence that [FND-05](FND-05-provider-rules.md) asks for before a replica serves: the same namespace on each, working credentials, the S3 feature and the required copies. The suite shows what goes wrong without it, and nothing checks it at startup | AVL-03 |
| Draining a replica during a transfer, and retries by a proxy | NET-03 |
| Files of 525 MB, and the latency budgets of FND-02 | LAB-01 |
| Attachments through emergency access and the organization admin routes. They share the code that was tested | FIL-03 |
