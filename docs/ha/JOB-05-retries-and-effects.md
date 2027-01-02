# JOB-05 Retries, overlap and external effects

This package applies to the opt-in PostgreSQL job store from [JOB-04](JOB-04-leases.md). Activation and fleet cutover belong to JOB-06.

## Scheduling and failures

All ten jobs scan current state. After the first cursor is established, coalesce missed cron occurrences into one scan identified by the latest due UTC instant. Each job runs at most one unpartitioned scheduled occurrence at a time. Leave the cursor in place while that occurrence is active or awaiting retry, so the next scan can cover work that became due in the meantime. Independent jobs can proceed in parallel. These handlers use unpartitioned identities, so the scheduler leaves partitioned records alone.

Claim at most three generations per occurrence, including takeovers. Retry a returned error after 15 seconds following attempt one and 30 seconds following attempt two, plus polling delay. Give an expired holder no additional delay beyond its lease and polling. The third error or expiry records a terminal failed **run**. Later occurrences can still scan eligible subjects. An attempt can renew for at most 15 minutes from database `claimed_at`. The holder stops early using monotonic time from before requesting the claim. Hitting the cap counts as an exhausted attempt even after partial progress. A recorded retry releases the old generation immediately. JOB-04's session fencing still applies before reassigning or retiring an expired attempt. A database outage can delay a retry or its outcome and never records a denial or rejection on the subject.

A poll reconciles the open occurrence before looking for new ones. Serializing those decisions avoids the JOB-04 backlog of overlapping occurrences, where each additional expired run cost another poll. On upgrade with coordinated workers drained, retain the newest unfinished unpartitioned occurrence per job and record other unfinished occurrences as superseded. The retained scan covers their work. If PostgreSQL cannot terminate a stale holder or wait out its transaction, the blocked job logs a warning and cannot claim a newer occurrence until the stale session ends. Independent jobs continue. Existing standalone deployments have no coordination state to migrate.

## Job policies

Every row uses the three-attempt policy and coalesces missed occurrences into one scan. Handler storage failures and failed effects propagate to the shared run outcome. Already changed or ineligible subjects are ordinary skips. Reads distinguish absence from failure.

| Job | Ordering, eligibility and replay |
|---|---|
| `purge-sends` | Recheck the deletion date under a lock. Commit the revision, deletion audit event and any file-cleanup intent with the row deletion. Confirm the intent and absence of the live Send before deleting its file directory. A repeated delete is harmless. |
| `purge-trashed-ciphers` | Acquire DB-06’s authority fence, lock the cipher through the shared model helper, then recheck that it is still old trash. Commit revisions and attachment-cleanup intents with the SQL deletion. Confirm the intent and absence of the attachment before deleting bytes. Missing bytes count as success. An ambiguous commit can leave its intent to be drained by a later attempt. |
| `send-incomplete-2fa-notifications` | Check ownership, the same login attempt, its current cutoff and the current recipient before mail. After SMTP acceptance, delete only that attempt. Its receipt can be lost after submission. If the ambiguous-delivery budget or the age limit is exhausted, warn and remove that exact login. A later login on the same device can create a new alert. |
| `emergency-request-timeout` | Approve only the same still-initiated request at or after its deadline, with the grantee revision and separate mail intents for the two recipients. Only the timeout job delivers these notices. Before delivery, check ownership, the intent and current recipient. A grantee notice additionally requires the same recovery and participants to remain approved. Updates unrelated to approval do not invalidate it. The grantor notice describes an approval that happened, including after grantee removal. Grantor rejection or removal cancels it in the same transaction. A sent notice can repeat if its receipt did not commit. |
| `emergency-notification-reminder` | First perform the timeout evaluation when its schedule is enabled, even when the timeout cron occurrence is not due. A writer failure during that evaluation stops the reminder attempt. Missing initiation dates are excluded. Lock timeouts and malformed recoveries are reported as subject failures while evaluation and reminders continue for other users. Before SMTP, recheck ownership, the same still-initiated recovery, the live deadline and reminder date, and the current recipient. Record the reminder for the same recovery after acceptance, or immediately after recheck if mail is off. A receipt that changes no row leaves the submission ledger intact. Warn when the reminder budget is exhausted. A retry after the deadline skips delivery. Acceptance before an unrecorded receipt can cause a duplicate inside the window. |
| `purge-auth-requests` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `purge-duo-contexts` | Conditional SQL delete of expired rows. No external effect, safe to repeat. |
| `event-cleanup` | Age-based SQL delete in transactions of at most 1,000 rows. Continue from the last UUID within an attempt and keep committed batches after expiry. No external effect, safe to repeat. Send audit events use their insertion time and the existing retention rule. |
| `purge-incomplete-sso-auth` | Age-based SQL delete. No external effect, safe to repeat. |
| `purge-sends-otp` | Expiry-based SQL delete. No external effect, safe to repeat alongside Send deletion. |

## Schema and effect boundary

Add retry scheduling and single-open-run enforcement to the opt-in migration set. Add pending effect records for file deletion and mail, containing identifiers, the object or recovery version, the timeout mail role and access type, and attempt metadata. They contain no mail content or recipient address. File intents persist until deletion succeeds. Drain them even if new trash cleanup is disabled. Each mail identity permits up to three unconfirmed submissions within 24 hours of its first reservation. An intent that has never been attempted remains eligible regardless of its age. A reservation commits before submission. Explicit SMTP rejections and connection-establishment failures return the reservation. Network failures whose delivery outcome is unclear, timeouts after establishment and process death keep it charged. Timeout notices are discarded on exhaustion with a warning and are never created with mail off. Reminder attempt rows remain while their recovery can still generate that mail, so later occurrences cannot reset the count. Exhausted login identities are retired to allow subsequent logins from the same device to be recorded. Successful or obsolete effects are removed under a lease. Archive or drain outstanding effects before rolling back this schema.

No SMTP or object-store call takes place inside a write transaction. The database check and external submission cannot be atomic. A worker paused after the check can still submit when it resumes. The configured mail transports provide no idempotency key, so a crash after SMTP acceptance and before a receipt can produce duplicates. The run limit applies per scheduled occurrence. Mail has a separate limit per message identity, even across occurrences or when a relay takes the message but fails to acknowledge it. Coordinated mail has a fixed 40-second overall budget, including sendmail, independent of the SMTP connection timeout. A live holder can wait for a renewal outside the write transaction before starting the next message. It checks the budget again after reservation and before submission. File retries use the same object key and report errors after attempting other objects.

## Operational limits and handoff

| Limit | Consequence |
|---|---|
| Three attempts of at most 15 minutes | A stalled occurrence can delay its job for roughly 48 minutes including polls. Three interrupted attempts during a rolling restart can also exhaust it. |
| Eligibility windows and daily schedules | A reminder can miss its window after exhaustion. A daily purge can wait until the next tick following dependency recovery. |
| Handler locks | DB-06 sets a 5-second PostgreSQL lock timeout in handler transactions. A busy emergency relation does not suppress reminders to other users. Event cleanup commits each batch before scanning the next. |
| SMTP uncertainty | Closing a connection before its greeting, not offering STARTTLS, and sendmail exit 75 remain counted as ambiguous. A relay that accepts a message but never answers QUIT can receive up to three copies and then cause a false "not delivered" warning. |
| Refunded attempts | DNS, TCP establishment and TLS handshake failures, and explicit SMTP rejections return the reservation. Refunds retain the first-attempt time: an outage or rejection lasting more than 24 hours still retires the notice with a warning. |
| Upgrade | JOB-04 workers running against the JOB-05 schema are unsupported. Migrate the job store before selecting it, and drain and fence old workers and replicas with a different jobs selection first. An old worker can claim a waiting retry without clearing `retry_at`. Mixed selections also disagree on cancelling grantor notices. |
| Clock and file recovery | Subject deadlines still use process time. NET-03 owns clock qualification. FIL owns repair of files orphaned before the migration or by API deletions. |

JOB-06 owns rollout ordering, qualification at production intervals and operational recovery after an exhausted occurrence. Terminal run history retention remains outside this package.

## Tests

| Test | What it proves |
|---|---|
| `job05_retry_limit_and_backoff` | Returned errors and expired holders share the three-generation bound, eligibility follows database time and the released generation cannot write. |
| `job05_coalesces_while_busy` | Concurrent polls cannot overlap one job and a later poll covers missed occurrences with the latest identity. |
| `job05_renewal_has_an_attempt_deadline` | Renewal cannot hold a stuck attempt indefinitely. |
| `job05_upgrade_supersedes_older_open_scans` | An opt-in migration retires the older scans and preserves independent partitions and jobs. |
| `job-04.test.mjs` | Stale generations cannot write, and refused SQL effects surface as errors. |
| `job-05.test.mjs` | Exercise crash windows, pause before submission, explicit rejection and slow acknowledgement, cross-occurrence budget and pruning, grantor cancellation through the model, late first delivery, subject rechecks and conditional receipts, ambiguous mail and file commits, live file preservation, and event batches across attempt expiry. |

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
| `node --test tools/fault-environment/job-05.test.mjs` | 19 subtests and their enclosing test passed on the DB-06 merge. Both crash cases produced one duplicate submission after SMTP accepted the first. A definite rejection was refunded and allowed a later delivery. The approval and file cleanup COMMIT faults preserved the original row on rollback or the pending intent on commit. Event cleanup kept the first batch after attempt expiry. |
| Single-feature builds with `RUSTFLAGS=-Dwarnings` | `sqlite`, `mysql` and `postgresql` passed. |
| `cargo clippy --locked --workspace --all-targets --all-features` | Passed with warnings denied. The host has stable Rust, so `RUSTC_BOOTSTRAP=vaultwarden` enabled this crate's existing nightly-only `unstable` feature for this command. |
| `cargo fmt --all -- --check` | Passed. |
| Mutation run | One instrumented build, 13 variants killed, zero survivors. Each fault scenario failed its relevant assertion. The instrumentation was removed after the run. |

| Mutated behavior | Witness |
|---|---|
| Fourth takeover and always-true lease check | The retry contract rejects generation four. The paused-sender scenario observes more than one submission. |
| Deadline check, revision update, or grantor cancellation omitted | The changed-deadline recovery is approved wrongly. The grantee revision stays unchanged. Model rejection or removal leaves notices pending. |
| Age limit or attempt pruning omitted | An expired message is submitted. The obsolete journal row remains. |
| Incomplete-login recheck or receipt matches a newer login | The stale candidate sends mail. The receipt removes the newer login. |
| Reminder recheck or guarded receipt omitted, or zero-row receipt clears the ledger | A reminder sends after its eligibility changed. The receipt marks a newer recovery. A receipt that updates no recovery removes the attempt record. |
| Live file check omitted | The scheduled deletion removes the bytes of a current Send. |

Three variants were left out of the mutation run. Removing the protected recovery identity comparison (`approve_no_identity`) is covered by the deadline recheck and use of the current locked row. Removing the exact pending-file intent lookup (`file_no_intent_check`) only repeats a harmless deletion behind the live-object check. Removing the mail-off enqueue guard (`intent_mail_off`) creates intents that the timeout job drops while mail is off. These omissions do not claim additional killed mutants.

CI owns the full feature and standalone database matrices. The JOB-03 optional pre-upgrade standalone binary comparison was left out of local verification.

### CI exit-crash diagnosis

The model-action fixture used a normal server pool with a nonzero minimum idle count. Checking out its connection started a background replacement on an r2d2 worker. Tokio joined the fixture's blocking work but did not own or join that worker, which could still be authenticating when libc ran OpenSSL's process-exit cleanup. The forced cancellation-selection flag only changes a boolean; it creates no pool or static task. This fixture starts neither a scheduler nor an SMTP server.

On Ubuntu 24.04 Linux arm64, Rust 1.100.1, PostgreSQL 18.7, with the workflow's `postgresql,s3` features and `CARGO_PROFILE_DEV_DEBUG=0`, 600 ordinary runs had no signal. Delaying an authentication response by a random 0–10 ms on each fourth connection exposed 35 SIGSEGV exits in 500 runs. A further core-enabled run exposed 9 in 200. Every failing test had already printed its successful result. The core shows the worker in `OPENSSL_LH_retrieve`, `HMAC_Init_ex`, `PQconnectPoll`, `PQconnectdb`, Diesel connection establishment and `r2d2::add_connection`, while the main thread is in `OPENSSL_cleanup` and libc `exit`. `enable_mimalloc` is off in this feature set. GDB register access under Rosetta was unavailable, so the x86_64 runner itself was not reproduced locally.

The fixture now uses the existing demand-driven `DbPool::job_fault_fixture` on the database already migrated by the lab replica. It starts no background idle replacement. The same delayed-authentication loop passed 500 times after this change. At `OPENSSL_cleanup`, GDB still sees parked r2d2 timer workers: the thread-pool dependency does not join them while draining its weak-reference reaper timers. No connection establishment remains in flight, and the runtime joins the checked-out connection's blocking drop. This is a fixture fix; production pool lifecycle and provider selection are unchanged.

| Follow-up check | Result |
|---|---|
| Linux server-fixture startup and graceful exit | 50 runs per entry point on `155207ec`, `7ebfbfb5` and the fix. JOB-03/04 ran on all three; JOB-05 ran on the two PR builds. No signals. |
| Linux connection-loss fixtures | Each of the nine JOB-04 and two JOB-03 fault points ran 50 times on main, the original PR and the fix. No failures or signals. |
| Linux real-handler fixture | 50 runs each on main, the original PR and the fix, all passed. |
| Linux production-time lease fixture | 50 completed passes on main and 50 on the fix, with pool caps of two or four. An overlapping setup exhausted PostgreSQL's 100-connection limit: one pool-open refusal and two fixture timeouts are recorded separately. One extra invocation was explicitly stopped while reducing overlap. No SIGSEGV occurred in this fixture. |
| PostgreSQL contracts with the harness's minimum idle count of one | 31 passed. An initial invocation with the default of two failed the deployment-switch fixture, which terminates a single old session; the harness configuration is required for that witness. |
| JOB-03/04/05 lab files, macOS arm64, PostgreSQL 18.7 | 40 tests passed, including DNS failure and an actual TCP connect timeout: zero charged attempts and one delivery after recovery. |
| Job and mail unit tests | 32 job tests and both new transport-classification tests passed. The latter include refused connection, DNS failure, TLS handshake failure and a closed established session. |
| Builds and lint | Single-feature `sqlite`, `mysql`, `postgresql` builds with `RUSTFLAGS=-Dwarnings`, all-features/all-targets workspace clippy with warnings denied, and formatting passed. Clippy used the existing `RUSTC_BOOTSTRAP=vaultwarden` allowance for the nightly-only feature. |
| Three follow-up mutants | All killed. Disabling refunds left three charged DNS attempts instead of zero. Bypassing the last lease check sent two messages instead of one in five out of five runs; this witness ran after its predecessor with the log offset captured just before resuming the old worker. Removing connection-error classification failed the transport unit test. Instrumentation remained outside the checkout. |
| Unrelated SQLite CI failure | `sso_client::tests::test_login_user_info_distinguishes_rejection_and_outage` passed 30 out of 30 isolated runs on Linux arm64, Rust 1.98.1, feature `sqlite`, with warnings denied. Its source is unchanged. |

The Linux build container had 4 CPUs and 6 GiB; PostgreSQL had 2 CPUs and 2 GiB. The model-action test is new to JOB-05. The main fixtures above did not reproduce a signal; that does not establish a general production shutdown guarantee.
