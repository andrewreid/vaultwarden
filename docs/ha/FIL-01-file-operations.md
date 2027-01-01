# FIL-01 File operations

[FIL-01](https://github.com/andrewreid/vaultwarden/wiki/HA-File-Storage#fil-01-characterize-file-operations) records the
standalone behaviour at `42fab506d9ca7d6d5baff85678b47ab69cc5f7ad` (FND-03). The fixtures use synthetic accounts
and files. The same HTTP and WebSocket client runs against filesystem and S3-enabled binaries.

## Reproduce

```sh
tools/standalone-baseline/run.sh sqlite
VW_BASELINE_FILE_STORAGE=s3 tools/standalone-baseline/run.sh sqlite
```

Each command accepts `mariadb`, `mysql` or `postgresql` in place of `sqlite`. The first runs the full FND-03 suite
plus filesystem file operations. The second runs just FIL-01 and builds with `sqlite,mysql,postgresql,s3` if
`VW_BASELINE_BIN` is unset. The stub listens on 127.0.0.1 with a free port, a synthetic bucket and synthetic
credentials in the storage URIs. Only attachments and Sends go to S3. Rocket scratch space, the RSA key and other
application paths remain local. The S3 test process routes unexpected non-loopback HTTP destinations to a closed local
proxy. The baseline workflow runs the four filesystem databases, then reuses the Cargo target for the SQLite S3 step.

Use `VW_BASELINE_BIN` to run a prebuilt binary. `VW_BASELINE_URL` runs the two client-only FIL-01 cases against an
existing instance. Use `--test-name-pattern=FIL-01` to select them without requiring a particular storage provider.
This mode creates synthetic accounts and vault data. It skips cases that need fixture storage, a fixture signing key,
fixed configuration or scheduler control. External mode exercises disabling and expiration. A deletion-date edit
uses the fixture-owned instance because an external instance may immediately purge the Send.

[Client fixtures](../../tools/standalone-baseline/file-operations.test.mjs),
[S3 fixture](../../tools/standalone-baseline/file-storage.mjs),
[response snapshots](../../tools/standalone-baseline/expected/),
[FND-03 runner and prerequisites](FND-03-standalone-baseline.md).

## Ordering

Arrows show handler order. A notification denotes an enqueue to the WebSocket hub. The socket and HTTP connection can
deliver in either order. The fixtures use a folder event as a marker on the same socket and capture frames before the
marker, including empty results. During a held S3 request, a second API call checks committed row state. Where the
request holds a database transaction, the probe sees the earlier committed view. On disk, the fixture reads bytes,
denies directory or file permissions and uses SQLite triggers to expose partial writes. Source references cover
in-process substeps without an external barrier. **Observed** means a fixture checked the outcome or state at a
barrier. **Inferred** means a forced failure and the state it left behind establish the order. **Source** marks steps
that the fixtures do not independently observe. Frame assertions after completion establish which frames arrived,
while source determines enqueue order relative to HTTP.

### Attachments

| Operation | Filesystem | S3 | Source and evidence |
| --- | --- | --- | --- |
| V2 reserve | Check cipher, size and quota → insert metadata → cipher update (0) → HTTP 200 with application upload path. | Same. No S3 call. | [ciphers.rs:1837](../../src/api/core/ciphers.rs#L1837). **Observed:** row and frame after response, grant before bytes. **Source:** insert precedes enqueue. |
| V2 upload | Check actual size and quota → update reserved size if within leeway and changed → write and close object → HTTP 200. No frame. | Same, with PUT after the adjusted size is visible. A second upload can overwrite the same key. The single PUT and the completion of a 6 MiB multipart upload are unconditional. | [ciphers.rs:1936](../../src/api/core/ciphers.rs#L1936), [util.rs:971](../../src/util.rs#L971). **Observed (S3):** adjusted size and no frame at held PUT. **Inferred (filesystem):** adjusted size survives a failed write. An old grant reads replacement bytes in both modes. |
| V2 size mismatch | Delete attachment row → attempt object delete → HTTP 400. No frame. | Same, with DELETE even for an unused reservation. | [ciphers.rs:1943](../../src/api/core/ciphers.rs#L1943). **Observed:** exactly 1 MiB deviation passes. One byte further away drops the row, with DELETE on S3 and no frame. **Source:** row is removed before object deletion. |
| Legacy upload | Validate multipart key, filename and quota → insert attachment row → write and close bytes → cipher update (0) → HTTP 200 with cipher. | Same with an unconditional PUT. | [ciphers.rs:1970](../../src/api/core/ciphers.rs#L1970), [ciphers.rs:2061](../../src/api/core/ciphers.rs#L2061). **Observed (S3):** row exists and no frame arrived at held PUT. **Inferred (filesystem):** row survives a failed write. In both modes quota includes reservations and invalid v2 sizes fail before insertion. |
| Grant and GET | Authorized metadata lookup → sign URL → HTTP 200 JSON. Separate token-checked GET opens bytes without SQL and returns 200 or 404. | Same metadata check → local presign with no S3 request → HTTP 200 JSON. Client GET goes directly to storage. | [ciphers.rs:1744](../../src/api/core/ciphers.rs#L1744), [attachment.rs:57](../../src/db/models/attachment.rs#L57), [web.rs:228](../../src/api/web.rs#L228). **Observed:** a missing object still gets a grant and GET returns 404. Local GET rejects a valid token scoped to another file. **Source:** token validation precedes the local file read and neither handler enqueues a frame. |
| Single delete | Delete attachment row → delete object → cipher update (0) → HTTP 200. | Same. DELETE sees the attachment absent and the parent cipher present. | [attachment.rs:123](../../src/db/models/attachment.rs#L123), [ciphers.rs:2742](../../src/api/core/ciphers.rs#L2742). **Observed (S3):** row gone, bytes present and no frame at held DELETE. **Inferred (filesystem):** failed delete leaves bytes without a row. Old grant gets 404 after successful deletion. |
| Cipher hard delete | Delete attachment rows and each object's bytes → delete cipher row → cipher delete (2) → HTTP 200. | Same. A held DELETE sees the parent present with the attachment already missing. | [cipher.rs:605](../../src/db/models/cipher.rs#L605), [ciphers.rs:2592](../../src/api/core/ciphers.rs#L2592). **Observed (S3):** held DELETE shows the parent still present and no frame. **Inferred (filesystem):** failure leaves the parent with the attachment row already removed. |
| Organization vault purge | Begin SQL transaction → delete attachment rows and objects, then cipher rows → commit → vault sync (5) → HTTP 200. | Same. A separate API read at the held DELETE still sees attachment metadata. | [cipher.rs:633](../../src/db/models/cipher.rs#L633), [ciphers.rs:2478](../../src/api/core/ciphers.rs#L2478), [db/mod.rs:368](../../src/db/mod.rs#L368). **Observed (S3):** separate reader sees the committed attachment row during DELETE. **Inferred (both):** statement failure restores SQL after bytes were removed. **Source:** the vault frame is enqueued after commit. The held DELETE checks metadata, with no socket barrier inside the transaction. |
| Account delete | Delete Sends first → delete personal cipher attachments and ciphers → delete account → logout (11) → HTTP 200. | Same. At attachment DELETE, Send row and bytes are already gone and the account is still usable. | [user.rs:509](../../src/db/models/user.rs#L509), [accounts.rs:2247](../../src/api/core/accounts.rs#L2247). **Observed (S3):** no frame at the held attachment DELETE. **Inferred (filesystem):** the failed attachment deletion leaves earlier Send cleanup effective. Logout arrives after a successful request in either mode. |
| Trash and scheduled purge | Soft delete updates cipher metadata and preserves attachments. Later the trash worker deletes attachment rows and bytes, then the cipher. | Same. The next run can finish a partial cipher delete after its attachment rows have disappeared. | [ciphers.rs:2579](../../src/api/core/ciphers.rs#L2579), [cipher.rs:660](../../src/db/models/cipher.rs#L660). **Observed (SQLite, both):** soft-deleted bytes remain until the worker purges the rows and files, without WebSocket frames. **Inferred (S3):** a failed trash DELETE leaves an orphan after retry. **Source:** worker uses the same cascade as hard delete. |

### File Sends

| Operation | Filesystem | S3 | Source and evidence |
| --- | --- | --- | --- |
| Reserve | Check quota, signed length and deletion horizon → insert row → record creation audit event where applicable → HTTP 200 with application upload path. No frame. | Same. No object request. | [sends.rs:234](../../src/api/core/sends.rs#L234), [sends.rs:265](../../src/api/core/sends.rs#L265). **Observed:** row and upload path with no frame. Legacy `POST /api/sends` rejects file type. Reservations count toward quota. The cap is 525 MiB and the deletion horizon is 31 days. **Source:** creation audit event occurs after insert and before HTTP. |
| Upload | Validate file name and ID → probe object existence → compare exact length → write and close bytes → Send create (12) → HTTP 200. | HEAD precedes PUT. A single PUT has `If-None-Match: *`. A 6 MiB upload initiates multipart, writes 5 MiB and 1 MiB parts, then applies the condition at completion only. | [sends.rs:337](../../src/api/core/sends.rs#L337), [util.rs:971](../../src/util.rs#L971). **Observed (S3):** row and no frame at held PUT. A competing object makes the conditional PUT return 412, surfaced as HTTP 400. **Observed (both):** duplicate, invalid name and invalid ID leave the row. **Inferred (filesystem):** failed write leaves the reserved metadata. |
| Size mismatch | With no existing file, attempt recursive delete → delete OTP and Send metadata → Send delete (14) → HTTP 400. | Same, with LIST and no object DELETE when nothing is found. | [sends.rs:381](../../src/api/core/sends.rs#L381), [send.rs:293](../../src/db/models/send.rs#L293). **Observed:** row disappears, quota is released and delete frame arrives. S3 lists the missing object before completion. **Source:** OTP deletion follows storage cleanup. |
| Recipient token and metadata | Token issuance checks access and the limit. Metadata access with an issued token checks disabled and date validity → updates owner revision → Send update (13) → HTTP 200. Access count stays unchanged. | Same. No object request. | [auth/send.rs:74](../../src/auth/send.rs#L74), [sends.rs:419](../../src/api/core/sends.rs#L419). **Observed:** frame and unchanged access count. With an existing token, metadata can still be read after the last file grant is consumed. **Source:** owner revision update precedes the enqueue. |
| File grant | Check access, file ID and limit → conditionally increment SQL access count → Send update (13) → sign URL → HTTP 200 JSON. | Same with presign. Grant can succeed before upload and causes no S3 request. | [sends.rs:450](../../src/api/core/sends.rs#L450), [send.rs:249](../../src/db/models/send.rs#L249). **Observed:** owner sees the count before GET and only two grants succeed. Disabling, expiration and deletion date each deny new grants and metadata access even with an existing recipient token. **Source:** conditional SQL update precedes enqueue and signing, with audit after signing. |
| Download | Validate signed token and path → open object. No access count change or frame. | Client fetches presigned URL directly. No API-side count change or frame. | [sends.rs:509](../../src/api/core/sends.rs#L509). **Observed:** a second GET uses the same grant without another use. A local token scoped to another file is rejected. Disabling, changing dates or exhausting uses leaves an existing URL usable while the bytes and download grant remain valid. |
| Delete | Bump owner revision → attempt recursive object delete → delete OTP and Send rows → Send delete (14) → HTTP 200. | LIST by Send prefix, then DELETE for the fixture's sole object. The row is still visible while DELETE is blocked. | [send.rs:293](../../src/db/models/send.rs#L293), [sends.rs:625](../../src/api/core/sends.rs#L625). **Observed (S3):** bytes and row still present and no frame during held DELETE. **Inferred (filesystem):** failed SQL DELETE leaves a row without bytes. **Source:** revision is bumped before storage even if deletion later fails. Recursive storage errors are ignored and OTP deletion follows storage. |
| Account and scheduled deletion | Account delete uses the Send deletion sequence before personal cipher cleanup. The Send worker selects by deletion date and uses the same sequence without a WebSocket frame. | Same. The purger also ignores recursive storage failures and can finish with orphaned bytes. | [user.rs:509](../../src/db/models/user.rs#L509), [sends.rs:62](../../src/api/core/sends.rs#L62), [send.rs:359](../../src/db/models/send.rs#L359). **Observed (SQLite, both):** expiration alone leaves the Send and bytes visible to the owner. Deletion date triggers silent cleanup. **Observed (S3):** held worker DELETE still shows the row and a failed storage delete leaves orphaned bytes. **Source:** the worker dispatches the same model deletion as account cleanup. |

## Download links

| | Attachment | File Send |
| --- | --- | --- |
| Filesystem | `/attachments/<cipher>/<file>?token=<JWT>`, RS256, issuer suffix `file_download`, subject cipher ID and separate `file_id`, `exp - nbf = 60` seconds. | `/api/sends/<send>/<file>?t=<JWT>`, RS256, issuer suffix `send`, subject `<send>/<file>`, `exp - nbf = 120` seconds. |
| S3 | Direct presigned GET on the configured endpoint at the attachment key, `X-Amz-Expires=60`. | Direct presigned GET on the Send key, `X-Amz-Expires=300`. |

Both providers return the grant in 200 JSON. Downloads are fetched with redirects disabled in the fixture. The
cipher-listing attachment URL is still an unsigned application URL and in these runs returns 422 when called without
the required token. API responses and local downloads carry `no-cache, no-store, max-age=0`. Direct GET response
headers are the storage endpoint's. The JWT guard allows 30 seconds of clock leeway. Both local GETs reject a signed
fixture token whose expiration is beyond that leeway. The client fixture checks presign parameter shapes and advertised lifetimes. The S3 stub checks credential scope,
bucket and key. Signature verification and real-store expiry enforcement are outside the fixture.
[attachment.rs:57](../../src/db/models/attachment.rs#L57),
[sends.rs:509](../../src/api/core/sends.rs#L509), [auth.rs:132](../../src/auth.rs#L132),
[auth.rs:452](../../src/auth.rs#L452), [auth.rs:580](../../src/auth.rs#L580).

## Failure leftovers

| Fault | Observed API and notification | Leftovers and retry |
| --- | --- | --- |
| V2 attachment PUT denied (S3 403 or unwritable local parent) | 400, no upload frame. | Live attachment row has the corrected size and no bytes. Reservation has already notified devices. |
| Legacy attachment PUT fails (S3 500 or unwritable local parent) | 400, no frame. | Live row without bytes even though there was no successful creation response. |
| Send PUT fails before an object is created (S3 500 or unwritable local parent) | 400, no frame. | Live reserved row without bytes. Repeating the upload with storage restored succeeds. |
| Filesystem Send write runs out of space after opening the final path | Upload returns 400. Retrying returns 400 `File has already been uploaded.`. A grant and GET still return 200. | Review reproduced 3,932,160 bytes of a 6,291,456-byte Send at the final path. A seeded short file in the fixture reproduces the retry refusal and download of truncated bytes. |
| Filesystem attachment write fails partway through the final-path write | The shared writer propagates the error. A grant and GET can still return 200 with short bytes. | Same direct-write hazard follows from the shared writer. The seeded short attachment remains readable with the original metadata size. Retrying the same v2 upload replaces it. Legacy creates another ID and has no same-ID retry operation. |
| Granted GET fails (S3 403 attachment, 500 Send, unreadable local file) | The direct store returns the injected error. Local GET returns 404. | Rows and bytes remain. The Send has consumed a use at grant time. |
| Single attachment DELETE fails (S3 403 or unwritable local parent) | 400, no frame. | Attachment row gone with orphaned bytes. Existing grant can still read them once storage allows reads. |
| Hard cipher DELETE fails on its attachment (S3 500 or unwritable local parent) | 400, no frame. | Cipher row stays, attachment row is gone, bytes are orphaned. Retrying removes only the cipher. |
| Organization purge DELETE fails on its attachment (S3 500 or unwritable local parent) | 400, no frame. | SQL rollback preserves attachment and cipher rows. The failing object is unchanged. Retrying with working storage completes. |
| Send recursive DELETE fails (S3 403 or unwritable local parent) | 200 and Send delete (14), or silent scheduled completion. | Send row gone with orphaned bytes. A previously issued grant still reads them. |
| Account delete fails on an attachment (S3 403 or unwritable local parent) | 400, no logout. | Earlier Send cleanup is already effective. Account and cipher remain, attachment row is gone, bytes are orphaned. A retry deletes the account and leaves the orphan. |
| SQLite Send DELETE trigger aborts after object removal | 400, no frame. | Live Send row without bytes. An earlier grant now returns 404. A retry after the SQL fault clears removes the row. |
| SQLite cipher DELETE trigger aborts organization purge after object removal | 400, no frame. | Cipher and attachment rows return after rollback, without bytes. An earlier grant returns 404. A retry completes. |
| S3 DELETE fails during trash purge | No HTTP completion or WebSocket frame. | A later tick removes the cipher after the attachment row was removed by the first attempt. The object survives both ticks. |

The fixtures demonstrate both directions of the inconsistency in
[attachment.rs:123](../../src/db/models/attachment.rs#L123), [send.rs:293](../../src/db/models/send.rs#L293)
and [cipher.rs:633](../../src/db/models/cipher.rs#L633). The Send grant consumes a use before it is known whether the
bytes can be delivered. URL signing itself occurs after the increment and frame enqueue
([sends.rs:450](../../src/api/core/sends.rs#L450), [sends.rs:481](../../src/api/core/sends.rs#L481)).
Filesystem storage builds an OpenDAL operator without an atomic-write directory
([storage.rs:69](../../src/storage.rs#L69), [util.rs:971](../../src/util.rs#L971)). The Send existence guard does
not compare file length before refusing a retry ([sends.rs:381](../../src/api/core/sends.rs#L381)). The legacy and
v2 attachment paths both use the overwrite writer ([ciphers.rs:1979](../../src/api/core/ciphers.rs#L1979)).

## Downstream decisions

- **FIL-02** must prove that a reservation on one replica can be completed and read through another, with scratch
  space remaining local. Verify the image's S3 feature, client reachability of the actual presign hostname and the
  application key and issuer continuity needed to serve local grants across replicas. Verify real-store expiry,
  conditional writes for single PUT and multipart completion, and multipart upload against the selected store.
- **FIL-03** must distinguish intended reservations, missing bytes and truncated objects, retain or retry deletions
  after row removal, and decide when successful delete may be reported. Define what to do with previously issued
  grants, which can still read orphaned bytes, and with a counted use when URL issuance or delivery fails. Exercise
  a process kill mid-write, aborted multipart, overwrite during a read and a lost response after commit.
- **DB-06** must account for compound cascades and commit boundaries. A SQL rollback can restore references only.
  Keep irreversible storage effects outside a rollbackable transaction or identify recoverable exact versions.
  Specify durable account-delete progress when some of its children have already been removed. Exercise COMMIT
  failure, connection loss after object deletion and rollback on the other databases.
- **JOB-01** can supply `VW_BASELINE_SQL_CLIENT` to extend the backdated purge and statement-failure cases beyond
  SQLite once equivalent SQL and fault setup are available.

## Evidence and limits

| Acceptance area | Fixture and observations |
| --- | --- |
| Reservation, uploads and limits in both modes | `attachment reservation`, `file Send reservation` and `size, quota, mismatch and legacy upload`. Compare row state, bytes, notification types and HTTP status around each write. |
| Access, links and expiry in both modes | Both reservation cases. Assert response headers, URL signatures and lifetime fields, pre-upload grants, direct reads with redirects disabled, local verifier expiry, max-access accounting and independent Send date cutoffs. |
| Deletion and scheduled purge | Single-delete portions of the reservation cases, `deletion cascades`, and `scheduled purge`. Check rows, objects and WebSocket types for explicit deletes and silence from workers. |
| Ordering under failure | `storage faults` and `rollback and SQL failure`. HTTP, object state, owner APIs and socket barriers cover the two partial failure directions. |

SQL triggers and scheduler backdating run on SQLite. These two cases skip on MariaDB, MySQL and PostgreSQL.
The triggers abort a DELETE statement. COMMIT failure, connection loss and rollback on the other backends remain
unverified. The permission faults require an unprivileged process. The S3 fixture checks list-before-delete, single
PUT and successful multipart upload. Real providers, aborted multipart, object version IDs, lifecycle rules and
store retries remain unqualified. The fixtures seed short local files rather than filling a disk. Process interruption,
presign generation failure, response loss after commit and per-recipient delivery failure are outside the fixture.
The fixtures cover ordinary owner access and the organization purge.
Admin and emergency attachment aliases share the signing code and are outside this matrix.

### Deliberate mutations

Each mutation group was enabled alone in a test binary built from a temporary copy of the pinned source. The first
five ran in SQLite S3 mode against a control that passed all seven fixtures. The review additions exercised the
conditional PUT and the disabled flag in SQLite S3 mode, and the two token scope checks in SQLite filesystem mode.
The stock binary passed both modes and the review mutation binary passed the two selected S3 cases with its switches off.

| Change | Failing assertion |
| --- | --- |
| Move Send object deletion after the Send SQL delete | Owner GET returned 404 during the held object DELETE. |
| Notify on V2 attachment upload | The upload emitted an unexpected cipher frame through the folder marker. |
| Increment Send access count by zero | After the first file grant the owner still saw zero uses. |
| Change the Send S3 presign lifetime from five to six minutes | The grant advertised 360 seconds instead of 300. |
| Ignore the Send expiration date | Metadata access with an existing recipient token emitted an unexpected Send update frame. |
| Omit the Send S3 write precondition | The first Send PUT lacked `If-None-Match: *`. |
| Ignore the Send disabled flag | Metadata access with an existing recipient token emitted an unexpected Send update frame after disabling the Send. |
| Skip local download-token scope validation | Both local GET fixtures returned the second file's bytes where they expected 404. |
