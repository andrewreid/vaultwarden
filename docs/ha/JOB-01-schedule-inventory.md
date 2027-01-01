# JOB-01 Schedule inventory

What the scheduled jobs of a Vaultwarden process do today, and the fixtures that hold them to it, so that
[JOB-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Background-Jobs#job-02-extract-a-scheduler-interface-and-local-jobstore)
can show that it changes nothing. Work package
[JOB-01](https://github.com/andrewreid/vaultwarden/wiki/HA-Background-Jobs#job-01-characterize-existing-schedules).

Line numbers are those of `42fab506`, whose `src` has only gained tests since the pinned commit `8c567d95`. Statements marked **F** are
checked by a fixture of this package, those marked **F3** by one of [FND-03](FND-03-standalone-baseline.md). The others
come from reading the code.

## The scheduler

`schedule_jobs` (`src/main.rs:653-762`) is called once at startup, after the migrations and before Rocket listens
(`src/main.rs:90-91`). It starts a thread with a Tokio runtime of its own, registers up to ten jobs with
`job_scheduler_ng` 2.5.0, and then ticks and sleeps in turn.

| Aspect | Behaviour |
|---|---|
| Syntax | `cron` 0.17: seconds first, an optional year last, days of the week counted from Sunday = 1. An expression that doesn't parse stops the startup (`src/config.rs:1368-1411`) |
| Timezone | **Always UTC.** `JobScheduler::new` uses offset 0 and nothing calls `set_timezone`. `TZ` has no influence on when jobs run (**F**), nor on what is due, as all handlers compare with `Utc::now()`. It only shows in the date in the mail about an incomplete login (`src/mail.rs:561`) |
| Empty schedule | The job isn't registered, so its work piles up until it is enabled (**F**, **F3**). There is no message about it. A schedule of only spaces isn't empty and doesn't parse |
| Poll interval | `JOB_POLL_INTERVAL_MS`, 30000 by default, is slept after each tick. A job starts up to one interval late |
| `JOB_POLL_INTERVAL_MS=0` | Logs `Job scheduler disabled.` and returns before anything else: no thread, no job, whatever the schedules are (**F**, **F3**). Nothing else does this work |
| First tick | Only notes the time. No job runs at startup, and **nothing that was due while the process was down is made up for** (**F**) |
| Several occurrences between two ticks | Run once (**F**), as `limit_missed_runs` is 1. A job can't run more often than the poll interval |
| Order | Within a tick, jobs start in the order in which they are registered. They are spawned on a runtime with several threads and not awaited, so this is no order of execution |
| Overlap | **A run doesn't wait for the one before it**, neither of the same job nor of another (**F**) |
| Failure | No outcome is kept and no run is retried. A handler that gets no connection within `DATABASE_TIMEOUT` (30 s) logs an error and gives up until its next schedule. One that fails to read its rows panics (`.expect`), which ends that run only, but ends the process in builds with `panic = "abort"` (`release-micro` and `ci`) |
| Shutdown | Runs in progress aren't waited for, and can stop between any two statements or mails |
| Changes at runtime | The schedules and the poll interval only apply at startup. The admin page can change the limits and mail settings that the handlers read, which apply from the next run |

Jobs share the database pool with the requests (`DATABASE_MAX_CONNS`, 10), and each run holds a connection until it
ends. The three that send mail hold it while they wait for the SMTP server, for up to `SMTP_TIMEOUT` (15 s) per mail.

## The jobs

In the order in which they are registered. **Due** is the condition in the handler, with the clock of the process.

| # | Option and default (UTC) | Handler | Registered if | Due |
|---|---|---|---|---|
| 1 | `SEND_PURGE_SCHEDULE`<br>`0 5 * * * *` (`src/config.rs:602`) | `purge_sends`<br>`src/api/core/sends.rs:62` | schedule set | `deletion_date < now` (`src/db/models/send.rs:359`) |
| 2 | `TRASH_PURGE_SCHEDULE`<br>`0 5 0 * * *` (`:605`) | `purge_trashed_ciphers`<br>`src/api/core/ciphers.rs:112` | schedule set. Does nothing unless `TRASH_AUTO_DELETE_DAYS` is set, which it isn't by default | `deleted_at < now - days` (`src/db/models/cipher.rs:660`) |
| 3 | `INCOMPLETE_2FA_SCHEDULE`<br>`30 * * * * *` (`:608`) | `send_incomplete_2fa_notifications`<br>`src/api/core/two_factor/mod.rs:220` | schedule set. Does nothing without mail or with `INCOMPLETE_2FA_TIME_LIMIT=0` | `login_time < now - limit`, 3 minutes by default (`src/db/models/two_factor_incomplete.rs:87`) |
| 4 | `EMERGENCY_REQUEST_TIMEOUT_SCHEDULE`<br>`0 7 * * * *` (`:614`) | `emergency_request_timeout_job`<br>`src/api/core/emergency_access.rs:808` | schedule set. Does nothing with `EMERGENCY_ACCESS_ALLOWED=false` | status `RecoveryInitiated` and `recovery_initiated_at + wait_time_days <= now` (`src/db/models/emergency_access.rs:128`) |
| 5 | `EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE`<br>`0 3 * * * *` (`:611`) | `emergency_notification_reminder_job`<br>`src/api/core/emergency_access.rs:882` | as 4 | status `RecoveryInitiated`, now in the last 24 hours before that deadline, and `last_notification_at` at least a day ago or not set |
| 6 | `AUTH_REQUEST_PURGE_SCHEDULE`<br>`30 * * * * *` (`:620`) | `purge_auth_requests`<br>`src/api/core/accounts.rs:2825` | schedule set | `creation_date < now - 15 minutes`, fixed (`src/db/models/auth_request.rs:216`) |
| 7 | `DUO_CONTEXT_PURGE_SCHEDULE`<br>`30 * * * * *` (`:623`) | `purge_duo_contexts`<br>`src/api/core/two_factor/duo_oidc.rs:341` | schedule set and `_ENABLE_DUO`, on by default | `exp < now`, in seconds (`src/db/models/two_factor_duo_context.rs:51`) |
| 8 | `EVENT_CLEANUP_SCHEDULE`<br>`0 10 0 * * *` (`:617`) | `event_cleanup_job`<br>`src/api/core/events.rs:437` | schedule set, `ORG_EVENTS_ENABLED` and `EVENTS_DAYS_RETAIN` other than 0. Not by default | `event_date < now - days` (`src/db/models/event.rs:420`) |
| 9 | `PURGE_INCOMPLETE_SSO_AUTH`<br>`0 20 0 * * *` (`:626`) | `SsoAuth::delete_expired`<br>`src/db/models/sso_auth.rs:142` | schedule set, even without SSO | `created_at < now - 10 minutes`, fixed (`src/sso.rs:23`) |
| 10 | `PURGE_SENDS_OTP`<br>`0 22 0 * * *` (`:629`) | `SendOTP::delete_expired`<br>`src/db/models/send.rs:509` | schedule set | `expiration_date < now` |

No job sends a push notification or a WebSocket message. Jobs 1, 2 and 4 set the revision date of the affected users, so
that their clients fetch the change on their next sync.

### Effects, and what a second runner would do

"Second runner" is a run that overlaps another: of a second process on the same database, or already today of the same
process.

| # | Needs | Effects, in order | Run again later | Second runner at the same time |
|---|---|---|---|---|
| 1 | Database, Send files | Per Send: revision date; folder of the file, **ignoring errors**; email codes; row; with `ORG_EVENTS_ENABLED`, events `SendDeleted*` for the owner and in each of their organizations | Nothing left to do. A Send whose row outlived its file is finished | **Logs the deletion twice**: deleting a row that is gone counts as success, so both log it. With local storage in separate data folders, the process that deletes the row may not be the one that has the file, which then stays |
| 2 | Database, attachments | Per cipher: revision dates; folder, collection, attachment, favourite and archive rows with the attachment files; row. No event, unlike 1 | Nothing left to do. Continues a deletion that was cut short | Harmless on shared storage: a missing row or file is accepted. Separate data folders leave files behind, as for 1 |
| 3 | Database, mail | Per login: **mail, then** delete the row | A refused mail is tried again at each run, without limit (**F**) | **A mail from each** (**F**) |
| 4 | Database, mail optional | Per request: status to `RecoveryApproved` **only if it still is `RecoveryInitiated`**; revision date of the grantee; then a mail to the grantor and one to the grantee | Nothing left to do. A refused mail isn't tried again, and the grant stands (**F**) | **One grant and one pair of mails** (**F**). The other run logs an error and goes on |
| 5 | Database, mail optional | Per request: `last_notification_at`, **whatever the status and date are by then**; then a mail to the grantor | At most one reminder per request. A refused one is lost, as the next would be due after the deadline (**F**) | **A reminder from each** that read the request before the other updated it (**F**) |
| 6, 7 | Database | Read the expired rows, delete them one by one, **ignoring errors** | Nothing left to do | Harmless |
| 8 | Database | One `DELETE`. An error is logged | Nothing left to do | Harmless |
| 9, 10 | Database | One `DELETE`. **An error is lost**: the result of the spawned task is dropped, and `map_res` doesn't log | Nothing left to do | Harmless |

Without mail, 4 and 5 still change the database: requests are granted, and count as reminded.

### Work that was missed

Every handler looks for what is due now, not for what was due at its schedule. So one later run does all that was missed,
at the next schedule after the start: up to an hour later for the hourly jobs, and a day for the daily ones. A process
that is never up at 00:05 UTC never empties the trash.

The reminder is the exception, because its window closes. If no run gets to a request during its last 24 hours, it is
granted without a reminder.

### Order between jobs

- **4 and 5.** The comment at `src/main.rs:691-693` says that timeouts should run before reminders, and registers them
  so. By default they don't: reminders are at minute 3 and timeouts at minute 7. This is harmless, as 5 itself skips a
  request past its deadline (**F**), so neither order sends a reminder for a request that is ready to be granted.
- **1 and 10.** Purging a Send removes its email codes as well, so either can go first.
- **1 and 8.** The Send purge writes events, which the event cleanup removes after their retention time.

## Fixtures

`tools/standalone-baseline/jobs.test.mjs`, as part of `run.sh` for every database.

**The clock.** The server has none that can be set, and this package isn't to add one. Each fixture therefore gives its
rows dates relative to the real clock: one three minutes past the limit of the job, and one three minutes short of it. A
test takes at most two minutes, so neither can change sides while it runs, and the outcome doesn't depend on the speed
of the machine. This runs the real binary with the real schedule evaluation on all four databases. Alternatives were a
library such as libfaketime, which is a new dependency and doesn't work the same on every platform, and unit tests in
Rust, which wouldn't cover the scheduler, and for which the handlers have no seam.

Rows are made through the API where a client can make them. `database.mjs` then changes their dates, or adds rows that
only a failed login leaves behind: with the SQLite of Node.js, or the client in the database's container. `mail.mjs` is an
SMTP server on the loopback address that keeps all mail, and can hold up or refuse it. All accounts and contents are
synthetic.

| Test | Asserts |
|---|---|
| cleanup jobs remove what is due and nothing else: one subtest for each of 1, 2, 3, 6, 7, 8, 9 and 10 | With `JOB_POLL_INTERVAL_MS=0` and all schedules due each second, rows, files and mailbox stay as they are. With only this job on, the row past the limit goes and the other stays. 1: the file too, and one event, by the server. 2: the attachment too. 3: one mail, with its text. The others send none |
| emergency access requests get one reminder, and are granted at their deadline | The same opt-out. Then 5 alone: one reminder for each of two requests in their last day, and none for one before it, one reminded less than a day ago, one with a wait of one day, and two past their deadline. No status changes. Then 4 alone: the two past their deadline are granted, with one mail to each side, and the grantee can view or take over the account, which was refused before. The one three minutes short of it isn't |
| a run doesn't wait for the one before it | With the mail held up, a second run of 3, 4 and 5 starts and sends. Two or more mails about one login, one of two reminders sent twice, and each grant mailed once |
| only the mail about an incomplete login is tried again when it is refused | The table above for a refused mail, and that only 3 sends once mail is accepted again |
| when jobs run | With `TZ` twelve hours ahead, a schedule for the current hour in UTC runs, and one for the local hour doesn't. With a poll interval of 2 s and a schedule due each second, three runs take at least three intervals |

Mail is compared with `expected/jobs.mail.*.json`. FND-03 keeps checking which jobs are registered by default, and that
each follows its own option.

### Changes that the fixtures have to notice

Each was made on its own to the server and `jobs.test.mjs` run on SQLite. Each failed the fixtures listed and no others,
and the same build without a change passed.

| Change | Failing fixtures |
|---|---|
| `schedule_jobs`: don't register `purge_auth_requests` | cleanup: `AUTH_REQUEST_PURGE_SCHEDULE` |
| `schedule_jobs`: register `SsoAuth::delete_expired` with `purge_sends_otp()` | cleanup: `PURGE_INCOMPLETE_SSO_AUTH` |
| `Cipher::purge_trash`: go by a limit 10 minutes later | cleanup: `TRASH_PURGE_SCHEDULE` |
| `Event::clean_events`: go by a limit 10 minutes earlier | cleanup: `EVENT_CLEANUP_SCHEDULE` |
| `Send::delete`: leave the file | cleanup: `SEND_PURGE_SCHEDULE` |
| `is_recovery_allowed`: an hour early | emergency access requests |
| `update_access_status_and_save`: also accept a request that is already approved | a run doesn't wait |
| Reminder: send the mail twice | emergency access requests; a run doesn't wait; only the mail about an incomplete login |
| Reminder: ignore `last_notification_at` | the same three |
| Incomplete login: delete the row before sending | a run doesn't wait; only the mail about an incomplete login |
| `schedule_jobs`: wait for 3 to end, instead of spawning it | a run doesn't wait |
| `schedule_jobs`: `set_timezone` to the local offset | when jobs run: UTC |
| `schedule_jobs`: `limit_missed_runs(0)` for 1 | when jobs run: what is missed |
| `schedule_jobs`: don't return when the poll interval is 0 | all cleanup fixtures; emergency access requests; a run doesn't wait |

### Results

With a `dev` build of `sqlite,mysql,postgresql` on macOS 27.3 (arm64), Node.js 24.15.0. Each is the whole baseline, old
and new.

| Database | Result |
|---|---|
| SQLite 3.53.2, bundled | 30 passed |
| MariaDB 12.3.3 | 30 passed |
| MySQL 9.7.4 | 30 passed |
| PostgreSQL 18.7 | 30 passed |

The counts include subtests. The fixtures add about 40 seconds per database.

This package also fixes a leak in the FND-03 test "jobs that run". It failed as soon as one of its servers did, and the
run could end before the others had removed their data folders. It now waits for all of them. With one job on the wrong
schedule, the old test left two folders behind and the new one none.

## Acceptance criteria

| Criterion | Evidence |
|---|---|
| Inventory every registered job | [The jobs](#the-jobs): all ten of `schedule_jobs`, the same as in FND-03's `jobs.json` |
| Dependencies, side effects and overlap risk | [Effects](#effects-and-what-a-second-runner-would-do), [order between jobs](#order-between-jobs) |
| Timezone and disabled schedules | [The scheduler](#the-scheduler) |
| Deterministic clock fixtures for cleanup | "cleanup jobs remove what is due and nothing else" |
| … for reminders and emergency approvals | "emergency access requests get one reminder, and are granted at their deadline" |
| … for `JOB_POLL_INTERVAL_MS=0` | The first stage of both |

## Findings

These are pinned or recorded as they are. None is fixed here.

1. **Mail is duplicated within one process today.** Runs of 3 overlap as soon as its mail takes longer than its schedule,
   a minute by default, and each sends its own mail about the same login. Reminders have the same flaw, with a smaller
   window.
2. While an SMTP server hangs, each overlapping run of 3 also keeps a database connection that requests need.
3. **With a wait of one day, no reminder is ever sent.** The request itself counts as a notification, and the next is due
   at the deadline. Pinned as `one-day-wait`.
4. A refused reminder is lost, and so is the mail about a grant.
5. 5 doesn't look at the status again before it sends, so a request that the grantor approves or rejects during the run
   can still get a reminder.
6. Database errors of 9 and 10 aren't logged, nor are those of single rows in 1, 2, 6 and 7.
7. The comment on the order of 4 and 5 doesn't match their default schedules.

What follows for the next packages:

- **JOB-02**: keep runs spawned and not awaited, UTC, no run at startup, one run for several missed occurrences, and no
  thread at a poll interval of 0. Waiting for a run to end would be an improvement, but it fails "a run doesn't wait for
  the one before it". That test is to change on purpose, not along the way.
- **JOB-03**: what is due depends on the clock of the process, not that of the database. A claim by database time doesn't
  change that, so replicas whose clocks differ still disagree on it. Catching up after an outage is new behaviour: today,
  a missed occurrence is skipped.
- **JOB-04**: 1, 2, 3, 6 and 7 write row by row without a transaction around the run. Only 4 checks what it changes.
  Job 5 has to check the status and `last_notification_at` in its update.
- **JOB-05**: 3 is at least once, 4 and 5 are at most once, and no mail carries a key that a relay could deduplicate by:
  its `Message-ID` is random (`src/mail.rs:770`). Evaluating timeouts before reminders needs more than the order of
  registration. An outage of a day can swallow a reminder.
- **JOB-06, FIL**: 1 and 2 need storage that all workers share.

## Not covered

- Two processes on one database. The overlap is shown within one process, where the handlers have as little protection
  from each other as they would have then. What a second runner does to 1, and the harmless ones, is from the code.
- A crash between a mail and the write that belongs to it. This is for JOB-05.
- The failures of the database and of the file storage described above, and S3.
- The default schedules by the clock: FND-03 pins their values, and the fixtures use others.
- Organization ciphers in the trash, and the events of a Send in an organization.
- `INCOMPLETE_2FA_TIME_LIMIT=0`, `EMERGENCY_ACCESS_ALLOWED=false`, `TRASH_AUTO_DELETE_DAYS` unset, and jobs 4 and 5
  without mail.
