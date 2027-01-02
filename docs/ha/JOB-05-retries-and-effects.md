# JOB-05 Retries, overlap and external effects

This package applies to the opt-in PostgreSQL job store from [JOB-04](JOB-04-leases.md). Activation and fleet cutover belong to JOB-06.

## Scheduling and failures

All ten jobs scan current state. After the first cursor is established, coalesce missed cron occurrences into one scan identified by the latest due UTC instant. Each job runs at most one unpartitioned scheduled occurrence at a time. Leave the cursor in place while that occurrence is active or awaiting retry, so the next scan can cover work that became due in the meantime. Independent jobs can proceed in parallel.

Claim at most three generations per occurrence, including takeovers. Retry a returned error after 15 seconds following attempt one and 30 seconds following attempt two, plus polling delay. Give an expired holder no additional delay beyond its lease and polling. The third error or expiry records a terminal failed **run**. Later occurrences can still scan eligible subjects. An attempt can renew for at most 15 minutes from database `claimed_at`. The holder stops early using monotonic time from before requesting the claim. Hitting the cap counts as an exhausted attempt even after partial progress. A recorded retry releases the old generation immediately. JOB-04's session fencing still applies before reassigning or retiring an expired attempt. A database outage can delay a retry or its outcome and never records a denial or rejection on the subject.

A poll reconciles the open occurrence before looking for new ones. Serializing those decisions avoids the JOB-04 backlog of overlapping occurrences, where each additional expired run cost another poll. On upgrade with coordinated workers drained, retain the newest unfinished unpartitioned occurrence per job and record other unfinished occurrences as superseded. The retained scan covers their work. If PostgreSQL cannot terminate a stale holder or wait out its transaction, the blocked job logs a warning and cannot claim a newer occurrence until the stale session ends. Independent jobs continue. Existing standalone deployments have no coordination state to migrate.

## Job policies

Every row uses the three-attempt policy and coalesces missed occurrences into one scan. Handler storage failures and failed effects propagate to the shared run outcome. Already changed or ineligible subjects are ordinary skips. Reads distinguish absence from failure.

| Job | Ordering, eligibility and replay |
|---|---|
| `purge-sends` | Recheck the deletion date under a lock. Commit the revision, deletion audit event and any file-cleanup intent with the row deletion. Confirm the intent and absence of the live Send before deleting its file directory. A repeated delete is harmless. |
| `purge-trashed-ciphers` | Lock and recheck that the cipher is still old trash. Commit revisions and attachment-cleanup intents with the SQL deletion. Confirm the intent and absence of the attachment before deleting bytes. Missing bytes count as success. An ambiguous commit can leave its intent to be drained by a later attempt. |
| `send-incomplete-2fa-notifications` | Check ownership, the same login attempt, its current cutoff and the current recipient before mail. After SMTP acceptance, delete only that attempt. Its receipt can be lost after submission. Keep the mail attempt count until the login row is gone or changes. |
| `emergency-request-timeout` | Approve only the same still-initiated request at or after its deadline, with the grantee revision and separate mail intents for the two recipients. Only the timeout job delivers these notices. Before delivery, check ownership, the intent and current recipient. A grantee notice additionally requires the same approval to remain current. The grantor notice describes an approval that happened, including after grantee removal. Grantor rejection or removal cancels it in the same transaction. A sent notice can repeat if its receipt did not commit. |
| `emergency-notification-reminder` | First perform the timeout evaluation when its schedule is enabled, even when the timeout cron occurrence is not due. Storage failure during that evaluation stops the reminder attempt. Malformed recoveries are skipped, and other eligible recipients are still processed. Before SMTP, recheck ownership, the same still-initiated recovery, the live deadline and reminder date, and the current recipient. Record the reminder conditionally after acceptance, or immediately after recheck if mail is off. A retry after the deadline skips delivery. Acceptance before an unrecorded receipt can cause a duplicate inside the window. |
| `purge-auth-requests` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `purge-duo-contexts` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `event-cleanup` | Age-based SQL delete in transactions of at most 1,000 rows to keep progress across the cap. No external effect, safe to repeat. Send audit events use their insertion time and the existing retention rule. |
| `purge-incomplete-sso-auth` | Age-based SQL delete. No external effect, safe to repeat. |
| `purge-sends-otp` | Expiry-based SQL delete. No external effect, safe to repeat alongside Send deletion. |

## Schema and effect boundary

Add retry scheduling and single-open-run enforcement to the opt-in migration set. Add pending effect records for file deletion and mail, containing identifiers, the object or recovery version, the timeout mail role and access type, and attempt metadata. They contain no mail content or recipient address. File intents persist until deletion succeeds. Drain them even if new trash cleanup is disabled. Each mail identity permits up to three reservations within 24 hours of its first intent. A reservation commits before submission. Timeout notices are discarded on exhaustion with a warning and are never created with mail off. Login and reminder attempt rows remain while their subject can still generate that mail, so later occurrences cannot reset the count. Successful or obsolete effects are removed under a lease. Archive or drain outstanding effects before rolling back this schema.

No SMTP or object-store call takes place inside a write transaction. The database check and external submission cannot be atomic. A worker paused after the check can still submit when it resumes. The configured mail transports provide no idempotency key, so a crash after SMTP acceptance and before a receipt can produce duplicates. The run limit applies per scheduled occurrence. Mail has a separate limit per message identity, even across occurrences or when a relay takes the message but fails to acknowledge it. Each submission must fit in the remaining local lease budget. Coordinated mail has an overall timeout of at most 40 seconds, including sendmail. File retries use the same object key and report errors after attempting other objects.

A poisoned occurrence can hold its job for roughly 48 minutes across three capped attempts and polls. A daily reminder can miss its window after exhausting its attempts. A daily purge can wait for its next tick following exhaustion, including after storage recovers. Three interrupted attempts during rolling restart can also exhaust a run. JOB-06 owns those timing and cutover decisions and must qualify the operational recovery procedure. Handler SQL keeps JOB-04's lease-based fencing and idle transaction timeout. It can wait on a row lock until the attempt cap. Event cleanup commits bounded batches to avoid rolling back the entire scan. These jobs still use process time for subject eligibility. NET-03 owns clock qualification. FIL owns repair of files orphaned before this migration or by API deletions. Terminal run history retention remains outside this package.

## Tests

| Test | What it proves |
|---|---|
| `job05_retry_limit_and_backoff` | Returned errors and expired holders share the three-generation bound, eligibility follows database time and the released generation cannot write. |
| `job05_coalesces_while_busy` | Concurrent polls cannot overlap one job and a later poll covers missed occurrences with the latest identity. |
| `job05_renewal_has_an_attempt_deadline` | Renewal cannot hold a stuck attempt indefinitely. |
| `job05_upgrade_supersedes_older_open_scans` | An opt-in migration retires the older scans and preserves independent partitions and jobs. |
| `job-04.test.mjs` | Stale generations cannot write, and refused SQL effects surface as errors. |
| `job-05.test.mjs` | Kill after SMTP acceptance but before receipt for incomplete-2FA and timeout-grantor mail. Pause and resume a stale sender around takeover. Check the cross-occurrence cap after ambiguous and rejected submissions. Exercise timeout and reminder overlap, malformed recovery isolation, grantor notice after grantee removal, eligibility rechecks, both sides of an ambiguous file cleanup commit, and event cleanup across three commits. |

## Standalone compatibility

| Backend | Difference |
|---|---|
| SQLite, MySQL/MariaDB, PostgreSQL | No observable differences expected. Shared scheduling, result propagation and effect ordering apply only to leased jobs. |

## Local evidence

| Check | Result |
|---|---|
| `cargo test --locked --features sqlite,postgresql --bin vaultwarden jobs::` | 35 unit tests passed. |
| PostgreSQL contracts in the JOB-03, JOB-04 and JOB-05 fault scenarios | 7 claim tests, 20 lease tests and 4 retry tests passed. |
| `node --test --test-concurrency=1` on the JOB-03 and JOB-04 lab suites | Both passed with PostgreSQL 18.7 in Apple container. JOB-04 includes the transfer to a new writer. |
| `node --test tools/fault-environment/job-05.test.mjs` | 11 subtests and their enclosing test passed. Both crash cases produced one duplicate submission after SMTP accepted the first. The restored cipher and extended Send survived the recheck. The cut before COMMIT preserved attachment rows. The cut after COMMIT preserved the cleanup intent, and takeover removed the file. |
| Single-feature builds with `RUSTFLAGS=-Dwarnings` | `sqlite`, `mysql` and `postgresql` passed. |
| `cargo clippy --locked --workspace --all-targets --all-features` | Passed with warnings denied. The host has stable Rust, so `RUSTC_BOOTSTRAP=vaultwarden` enabled this crate's existing nightly-only `unstable` feature for this command. |
| `cargo fmt --all -- --check` | Passed. |
| Fourth-takeover mutant | The same instrumented build passed with the switch off. With the switch on, `job05_retry_limit_and_backoff` failed because recovery issued generation four instead of ending the run. One killed, zero survivors. |

CI owns the full feature and standalone database matrices. The JOB-03 optional pre-upgrade standalone binary comparison was not run locally.
