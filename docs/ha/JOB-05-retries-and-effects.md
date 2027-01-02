# JOB-05 Retries, overlap and external effects

This package applies to the opt-in PostgreSQL job store from [JOB-04](JOB-04-leases.md). Activation and fleet cutover belong to JOB-06.

## Scheduling and failures

All ten jobs scan current state. After the first cursor is established, coalesce missed cron occurrences into one scan identified by the latest due UTC instant. Each job runs at most one unpartitioned scheduled occurrence at a time. Leave the cursor in place while that occurrence is active or awaiting retry, so the next scan can cover work that became due in the meantime. Independent jobs can proceed in parallel.

Claim at most three generations per occurrence, including takeovers. Retry a returned error after 15 seconds following attempt one and 30 seconds following attempt two, plus polling delay. Give an expired holder no additional delay beyond its lease and polling. The third error or expiry records a terminal failed **run**. Later occurrences can still scan eligible subjects. An attempt can renew for at most 15 minutes, so a handler blocked on a lock cannot renew forever. JOB-04's session fencing still applies before reassigning or retiring an expired attempt. A database outage can delay a retry or its outcome and never records a denial or rejection on the subject.

A poll reconciles the open occurrence before looking for new ones. Serializing those decisions avoids the JOB-04 backlog of overlapping occurrences, where each additional expired run cost another poll. On upgrade with coordinated workers drained, retain the newest unfinished unpartitioned occurrence per job and record other unfinished occurrences as superseded. The retained scan covers their work. Existing standalone deployments have no coordination state to migrate.

## Job policies

Every row uses the three-attempt policy and coalesces missed occurrences into one scan. Handler storage failures and failed effects propagate to the shared run outcome. Already changed or ineligible subjects are ordinary skips. Reads distinguish absence from failure.

| Job | Ordering, eligibility and replay |
|---|---|
| `purge-sends` | Recheck the deletion date under a lock. Commit the revision, deletion audit event and any file-cleanup intent with the row deletion. Confirm the intent and absence of the live Send before deleting its file directory. A repeated delete is harmless. |
| `purge-trashed-ciphers` | Lock and recheck that the cipher is still old trash. Commit revisions and attachment-cleanup intents with the SQL deletion. Confirm the intent and absence of the attachment before deleting bytes. Missing bytes count as success. An ambiguous commit can leave its intent to be drained by a later attempt. |
| `send-incomplete-2fa-notifications` | Immediately before mail, check ownership, the same login attempt, its current cutoff and the current recipient. After SMTP acceptance, delete only that attempt. A crash before the delete can cause another submission. |
| `emergency-request-timeout` | Approve only the same still-initiated request at or after its deadline, with the grantee revision and separate mail intents for the two recipients. Before each delivery, check ownership, the same approved recovery and the current recipient. Approval is conditional and commits once. A sent notice may be repeated if its receipt did not commit. |
| `emergency-notification-reminder` | First perform the timeout evaluation when its schedule is enabled, even when the timeout cron occurrence is not due. A failed evaluation stops the reminder attempt. Before SMTP, recheck ownership, the same still-initiated recovery, the live deadline and reminder date, and the current recipient. Record the reminder conditionally after acceptance. A retry after the deadline skips delivery. Acceptance before an unrecorded receipt can cause a duplicate inside the window. |
| `purge-auth-requests` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `purge-duo-contexts` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `event-cleanup` | Age-based SQL delete. No external effect, safe to repeat. Send audit events use their insertion time and the existing retention rule. |
| `purge-incomplete-sso-auth` | Age-based SQL delete. No external effect, safe to repeat. |
| `purge-sends-otp` | Expiry-based SQL delete. No external effect, safe to repeat alongside Send deletion. |

## Schema and effect boundary

Add retry scheduling and single-open-run enforcement to the opt-in migration set. Add pending effect records for file deletion and timeout mail, containing identifiers and recovery version only. Successful or obsolete effects are removed under the current lease. Subsequent attempts and occurrences can drain committed intents. File identifiers are never reused by supported creation flows. Archive or drain outstanding work before rolling back this schema.

No SMTP or object-store call takes place inside a write transaction. The database check and external submission cannot be atomic. A worker paused after the check can still submit when it resumes. The configured mail transports provide no idempotency key, so a crash after SMTP acceptance and before a receipt can produce duplicates. Retry limits apply per scheduled occurrence. Eligibility can carry forward across scans. File retries use the same object key.

The job store keeps terminal run records for diagnosis. Retention and repair of files orphaned before this migration are outside this package. JOB-06 owns deployment activation, cutover and production timing evidence.

## Test plan

| Test | What it proves |
|---|---|
| `job05_retry_limit_and_backoff` | Returned errors and expired holders share the three-generation bound, retries wait for database time, and the last failure is terminal. |
| `job05_coalesces_while_busy` | Concurrent polls cannot overlap one job and a later poll covers missed occurrences with the latest identity. |
| `job05_renewal_has_an_attempt_deadline` | Even successful renewal cannot keep a stuck attempt alive indefinitely. |
| `job05_emergency_reminders_evaluate_timeouts_first` | A reminder scan evaluates enabled timeouts before mail and uses current eligibility. |
| `job05_cleanup_intent_survives_commit` | A committed SQL delete remains discoverable when the worker never reaches object deletion. |
| `job05_reports_handler_failures` | Shared scans return storage or effect failures to the scheduler. |
| `job-05.test.mjs` | With loopback SMTP, kill the worker after acceptance and before the receipt, then observe takeover and the residual duplicate. |

## Standalone compatibility

| Backend | Difference |
|---|---|
| SQLite, MySQL/MariaDB, PostgreSQL | None planned. Shared scheduling, result propagation and effect ordering apply only to leased jobs. |
