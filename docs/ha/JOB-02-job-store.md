# JOB-02 Scheduler and JobStore

The scheduled jobs are now behind two interfaces: a clock, and a `JobStore` that says which process does a run. The only
store is the local one, which does what the server did before. Work package
[JOB-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Background-Jobs#job-02-extract-a-scheduler-interface-and-local-jobstore),
after [JOB-01](JOB-01-schedule-inventory.md) and under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

**Nothing changes for a standalone server**, except for [the frames of a backtrace](#exceptions). There is no new setting,
table, migration, dependency or output, and the fixtures of JOB-01 pass unchanged.

## Parts

All of it is in [`src/jobs.rs`](../../src/jobs.rs), and its tests in [`src/jobs/tests.rs`](../../src/jobs/tests.rs).

| Part | What it does |
|---|---|
| `schedule_jobs` | The entry point, called at the same place in `main` as before. Says how the parts below are put together |
| `Job` | The ten jobs, their order, when each is turned on, and the handler of each |
| `Scheduler` | Tells at each tick which jobs are due, and starts their runs |
| `start` | The poll interval first: with 0 it logs `Job scheduler disabled.` and returns, before any schedule is read. Otherwise the runtime and the thread `job-scheduler`, which builds the scheduler itself |
| `execute` | One run: claim, handler, then `complete` or `fail`. The handler is only called once there is a claim |
| `JobStore`, `LocalJobStore` | The contract below, and the store of a standalone server |
| `Clock`, `SystemClock` | The time and the sleep of the scheduler |
| `now` | The time that a handler goes by to tell what is due |

`job_scheduler_ng` still parses the schedules. Its own scheduler reads the system clock and can't be given another, so
`ScheduledJob::due` takes its place, with the same rule: the first occurrence after the last tick, if it isn't later
than now.

The ten places where a handler, or the query behind it, asks what is due now call `jobs::now()` instead of `Utc::now()`.
Nothing else in the handlers changes.

## Exceptions

**The clock in the handlers.** FND-05 gives JOB-02 `src/jobs.rs` and a few lines of `src/main.rs`. These ten lines are
outside of that, seven of them in files of DB-02. The campaign orchestrator granted this, as JOB-01 asks for tests of each
handler at its limit, and no clock in the scheduler alone reaches the handlers.

| File | Lines |
|---|---|
| `src/api/core/emergency_access.rs` | 826, 900 |
| `src/api/core/two_factor/mod.rs` | 232 |
| `src/db/models/auth_request.rs` | 219 |
| `src/db/models/cipher.rs` | 670 |
| `src/db/models/event.rs` | 429 |
| `src/db/models/send.rs` | 360, 513 |
| `src/db/models/sso_auth.rs` | 145 |
| `src/db/models/two_factor_duo_context.rs` | 52 |

- **The server does the same as before.** Outside of tests `jobs::now()` is a function of its own that only calls
  `Utc::now()`. The clock is read as often as before and at the same places, also in the closure that deletes the Send
  codes. Keep it so: a time taken when the run starts would be another behaviour. Only jobs use these operations.
- **The override only exists in tests.** It is a part of `src/jobs/tests.rs`, which doesn't compile in any other build, by
  a `compile_error!` at its top.
- **It is local to a task**, so a test that gives its run a clock changes nothing for what runs next to it
  (`the_clock_override_stays_in_its_task`).

**Backtraces.** Backtrace frames for a panicking job handler include the scheduler wrapper; message, target, level and
location are unchanged. The review of this package compared both binaries: the added frames are `vaultwarden::jobs::execute`
and those around it, and both servers keep scheduling after the panic. FND-05 doesn't count internal frames as output that
has to stay. Spawning each handler as a task of its own would avoid it, but then the run that holds the claim is another
task than the one that does the work, for no other gain.

## The contract

A **run** is a job, the UTC time in its schedule that it is for, and optionally a part of the work. A **claim** is the
right to do a run. It carries a **generation**, which is how a store tells the current holder from an earlier one.

The contract has two parts. What **every store** does is about one claim at a time. What keeps runs apart, and makes them
last, is only promised by a store that **declares `Fenced`**.

| Operation | Every store | In addition with `Fenced` | `LocalJobStore` |
|---|---|---|---|
| `claim(run)` | Returns a claim for that run, or `None` if it isn't for this process. A run only starts with a claim | Creates the run if it is new. Grants it to one process, and commits that before it returns. Returns `None` while another holds it, and **once it is completed** | Always grants it, with generation 1, **even if the same run is held or completed** |
| `renew(claim)` | Accepts a claim that hasn't ended, and keeps its generation | The claim lasts for a full lease from now, by database time. `Stale` if it has expired or was taken over | Does nothing. Its claims don't expire |
| `complete(claim)` | Ends this claim, as its run did its work | Checks owner, generation and expiry in the transaction that records it. `Stale` if any is off. The run is never granted again | Does nothing |
| `fail(claim)` | Ends this claim, as its run didn't. Whether it is tried again is up to the store | Checks as `complete` does. If it is tried again, `recover` returns it | Does nothing. The run isn't tried again |
| `recover(job)` | Claims a run of this job that the store wants to be done again, or returns `None` | One whose claim has expired, or that failed and is to be retried. Returns it with a higher generation, after which every operation on the earlier claim is `Stale` | Always `None`. It doesn't know of runs that were lost |
| `capabilities()` | What the store guarantees beyond the second column | `Fenced`. An HA profile also needs `Durable`, `Shared` and `Conditional` | `&[]` |

Each claim ends with exactly one call, of either `complete` or `fail`. Both take the claim by value, so the same claim
can't be ended twice. This doesn't keep its run from being claimed again.

**The local store promises no exclusion and no protection from a repeated run.** It keeps nothing, so two processes on the
same database both get every run. Only the operator can prevent that, as today: run one process, or set
`JOB_POLL_INTERVAL_MS=0` on the others.

`recover` returns one run at a time because a lease starts when it is granted: a process is only to take what it can
start. It is asked for one job, so that a process never gets a run of a job that it has turned off.

### What is tested of it

`execute` is tested with a store that records what it is asked: claim, call of the handler, and one end that matches how
the handler ended. That is what the scheduler owes a store.

**What a store owes the scheduler can't be tested with the local one.** A store that discards every renewal, completion and
failure, and never recovers a run, looks the same as the local store, because that is what the local store does. So
`store_lifecycle_contract` only shows that the operations work on a claim one after the other. It isn't evidence for the third
column above, and each provider additionally verifies its declared capabilities. JOB-03 supplies the assertions for those, in place of
that check.

### What came of a run

| The handler | The claim ends with |
|---|---|
| returns, or returns `Ok` | `complete` |
| returns an error | `fail` |
| panics | `fail`. The panic is logged as before |
| is cut off, as the process ends | Nothing. A fenced store finds it once the lease has expired |

Eight of the ten handlers return nothing and log their errors themselves. **Such a run counts as completed even if it got
no database connection.** Only the two for expired SSO logins and Send codes return their errors. Nothing depends on this
locally. A store that retries does, so JOB-05 has to make those handlers return their outcome.

### Errors

| `JobStoreError` | Meaning | What the holder or caller does |
|---|---|---|
| `Unavailable` | Nothing was done, and it may work later | No new run. A claim lasts until the time that it had |
| `Failed` | Nothing was done, and it isn't an outage. Added by [JOB-04](JOB-04-leases.md) | The same |
| `NotPermitted` | Nothing was done. The database role may not end the session of an earlier holder. Added by [JOB-04](JOB-04-leases.md#the-permission-that-it-needs) | The same. It doesn't pass by itself |
| `Stale` | The claim isn't current | Stop: no more durable work, and nothing sent |
| `Ambiguous` | It may have been done or not | After `claim`: don't run. If it was granted, it expires and is recovered. After `renew`: count from the last renewal that is known to have worked. After `complete` or `fail`: leave it, as the run may be recovered and done again |

The local store returns none of these. So `execute` drops an error without logging it, and JOB-03 has to surface it when it
adds a store that has errors.

### Leases

These are for the distributed store. The numbers are those of [FND-02](FND-02-service-objectives.md#job-takeover), J0 to J3,
which are pending as C5.

- A lease lasts 60 s from the last renewal that worked. Renewals are tried 20 and 40 s after it.
- The holder stops durable work and sends nothing more 50 s after it. It counts from **before** it sent the request, on a
  clock that can't be set. It doesn't compare the expiry with its own wall clock.
- Expiry is decided by the database's time only. Another process gets the run within 120 s of the fault.
- A claim alone doesn't protect what a handler writes. Each of its transactions has to check owner, generation and
  expiry itself.

The owner is `provider::INSTANCE_ID`, which the store adds itself, so it isn't part of `Claim`.

## The end of a run

JOB-01 asked for a marker that tells tests when every run that was started has ended. It is the handle that
`Scheduler::tick` returns for each run that it starts. A handle resolves after the handler has ended, in whatever way, and
the store has been told. The scheduler drops the handles, which neither waits for the runs nor stops them. Where a test
only has the running scheduler, it gets the same from a store that reports `complete` and `fail`.

It isn't visible from the outside. A log line would be, but FND-05 allows no new output, and a line at `trace` still shows
up for an operator who uses that level. So the black-box fixtures of JOB-01 keep their bounded observation, and what they
can't see is covered by the tests below.

## What stays as it was

| Behaviour of JOB-01 | Kept by | Test |
|---|---|---|
| Runs are spawned and not awaited, also if the one before is still at work | `tick`, `start` | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Schedules are in UTC | `due` only has `DateTime<Utc>` | `default_schedules_over_a_day`, with `TZ` twelve hours ahead |
| No run at startup, and nothing that was due before is made up for | The first tick only notes the time | `nothing_runs_at_the_start` |
| Several missed occurrences run once | `due` returns the first and moves on to now | `several_missed_occurrences_run_once` |
| A run starts at the first tick at or after its time | `due` | `a_run_is_due_from_its_time_on_and_only_once` |
| No thread and no job at a poll interval of 0, and no schedule is read | `start` returns first | `a_poll_interval_of_zero_builds_and_keeps_nothing`, `schedule_jobs_keeps_nothing_when_it_is_disabled` |
| The thread `job-scheduler` reads the schedules | `start` | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Each job reads the clock itself, and counts from its own last tick | `tick`, `ScheduledJob` | `each_job_has_its_own_reading_and_its_own_last_tick` |
| A schedule without a next time still moves on to now | `due` | `a_schedule_that_is_over_resumes_if_the_clock_goes_back_before_its_end` |
| The poll interval is slept after each tick, and read each time | `start` | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Runs are dispatched in the order of the jobs. Which handler is first to do something is up to the runtime | `Job::ALL` | `jobs_are_dispatched_in_their_order` |
| An empty schedule, `_ENABLE_DUO` and the event settings turn a job off | `Job::schedule` | `jobs_are_turned_off_by_their_schedule_or_feature`, `all_jobs_but_the_event_cleanup_are_on_by_default` |
| A panic ends only its run, and no run is retried | `execute`, `LocalJobStore` | `a_run_is_claimed_first_and_ended_once`, `local_store_promises_no_exclusion_and_keeps_nothing` |
| The log target of `Job scheduler disabled.` is `vaultwarden` | `target:` in `start` | [`tests/provider_startup.rs`](../../tests/provider_startup.rs) |

## What the controlled clock adds

- **Nothing starts late with the jobs off.** JOB-01 could only watch for 5.25 s, so a scheduler that says that it is
  disabled and starts after 5.75 s passed. Now `schedule_jobs` itself, as `main` calls it and with the configuration of the
  server, gets a probe in place of the database pool. It finds the probe dropped when it returns. No job can run without the
  pool, so nothing is left that could start one, however long one waits. No schedule is read either. A second test shows
  that the probe is kept and used when the jobs are on, and that the thread `job-scheduler` reads the schedules.
- **Limits to the millisecond.** Each of the ten handlers runs on a real SQLite database, with a row one millisecond before
  its limit, one at it and one after it. Duo contexts are dated in seconds, so there it is a second. The eight cleanup jobs
  leave a row that is exactly at its limit. A grant is given at its deadline, and a reminder is sent from exactly a day
  before it, or after the last one, until right before the deadline.
- **When the clock is read.** The two emergency jobs read it after their query and not before. If that takes an hour, a
  request that became due meanwhile is handled.
- **A clock that is set.** If it goes back, nothing runs until it passes an occurrence again, which then runs once more. If
  it goes forward, what it skips runs once.
- **The default schedules over a day**, at the default poll interval: 24 runs of each hourly job, 1440 of each that runs
  every minute and one of each daily job, all at their minute and less than one interval late.

### Changes that the tests have to notice

Each was made on its own, and `cargo test jobs::` run. All 22 tests pass without a change.

| Change | Failing tests |
|---|---|
| `schedule_jobs`: log that the jobs are disabled, and start them after 15 s | `schedule_jobs_keeps_nothing_when_it_is_disabled` |
| `schedule_jobs`: take a poll interval of 0 for 1 | the same |
| `schedule_jobs`: read the schedules before `start` | the same, and `schedule_jobs_keeps_the_pool_and_runs_when_it_is_enabled` |
| Build the scheduler although it is disabled | `a_poll_interval_of_zero_builds_and_keeps_nothing`, and 2 that need it to run |
| Build it on the thread of the caller | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Read the clock once for all jobs of a tick | `each_job_has_its_own_reading_and_its_own_last_tick` |
| Share one last tick between the jobs, moved on by each job | the same, and `jobs_are_dispatched_in_their_order` |
| Share it, moved on at the end of each tick | `each_job_has_its_own_reading_and_its_own_last_tick` |
| Keep the last tick of a schedule that has no next time | `a_schedule_that_is_over_resumes_if_the_clock_goes_back_before_its_end` |
| Reminders: read the clock before the query | `emergency_jobs_read_the_clock_after_their_query` |
| Timeouts: the same | the same |
| Call the handler before the claim | `a_run_is_claimed_first_and_ended_once`, `nothing_runs_without_a_claim` |
| Run each job at the first tick | 12, among them `nothing_runs_at_the_start` |
| Wait for each run to end before the next tick | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Run once for each missed occurrence | `several_missed_occurrences_run_once`, `each_job_has_its_own_reading_and_its_own_last_tick` |
| Evaluate schedules in the local timezone | `default_schedules_over_a_day`, which sets `TZ`. 4 more on a machine whose own timezone is half an hour off |
| Only run what is due before now, not at it | 7, among them `a_run_is_due_from_its_time_on_and_only_once` |
| Skip ticks while the clock is behind the last one | `a_clock_that_goes_back_repeats_what_it_passes_again`, `a_schedule_that_is_over_resumes_if_the_clock_goes_back_before_its_end` |
| Dispatch in the reverse order | `jobs_are_dispatched_in_their_order`, `each_job_has_its_own_reading_and_its_own_last_tick` |
| Swap the two emergency jobs in `Job::scheduled` | `default_schedules_over_a_day` and the two on which jobs are on |
| Don't end the claim of a run that panics | `a_run_is_claimed_first_and_ended_once` |
| Complete a run that failed | the same |
| Run without a claim | `nothing_runs_without_a_claim` |
| Let the handlers read the system clock | `handlers_go_by_the_controlled_clock_to_the_millisecond`, `emergency_jobs_read_the_clock_after_their_query`, `the_clock_override_stays_in_its_task` |
| Declare `Conditional` for the local store | `local_store_passes_the_smoke_test`, `local_store_promises_no_exclusion_and_keeps_nothing` |
| Make the module of the tests, and so the clock override, a part of the server | It doesn't compile |

The review of this package also compared the scheduler with that of `job_scheduler_ng` 2.5.0 on the same clock: 86,434
evaluations of jobs and 13,200 runs agreed, over three days of all default schedules and for schedules made to differ.

## For the next packages

- **JOB-03**
  - `Run::occurrence` is the first one since the last tick **of this process**. That is enough here. Two replicas that tick
    at different times can name different occurrences for the same missed stretch, and would both get a run. Derive it from
    the persisted cursor, and persist the advance of the cursor together with the runs that it makes due.
  - Use database time for expiry, and fence by owner and generation.
  - Surface the errors of the store. The path that there is now is silent, as the local store has none.
  - Call `renew` and `recover`, which nothing does so far, and remove the `allow(dead_code)` from what is then used.
  - Run `store_lifecycle_contract` and add assertions for the store's declared capabilities with two distinct owners,
    including stale completion and a completed run that is claimed again. JOB-04 adds expiry, takeover and recovery
    of a claim whose grant was ambiguous when the store declares `Fenced`.
  - `Job` has no persisted name yet. Give each one that doesn't change when the code does.
  - Handlers still go by the clock of the process, see JOB-01. `jobs::now()` is the one place to change that.
- **JOB-04**: the check inside the transactions of the handlers, and the stop at 50 s. Done, see
  [JOB-04](JOB-04-leases.md). Handlers are now called with the lease of their run, which is `None` for the local store.
- **JOB-05**
  - Eight handlers report success even when they have logged a failure. Retries need outcomes with types.
  - The order of the jobs can't enforce that timeouts are evaluated before reminders. It only orders their dispatch, and
    both then run at the same time.

## Acceptance criteria

| Criterion | Evidence |
|---|---|
| Existing scheduling and handler behavior passes the fixtures with one process and no new tables | [Results](#results). The fixtures and migrations are unchanged |
| Define claims, renewals, completion, failure and recovery | [The contract](#the-contract), the trait `JobStore`, with [what is tested of it](#what-is-tested-of-it) and what JOB-03 has to add |
| Local mode advertises no distributed exclusion guarantee | `LocalJobStore::capabilities` is `&[]`, and `local_store_promises_no_exclusion_and_keeps_nothing` shows that it grants the same run twice |

### Results

On macOS 27.3 (arm64) with Node.js 24.15.0, a `dev` build of `sqlite,mysql,postgresql`, and the whole baseline.

| Database | Passed | Failed | Skipped |
|---|---|---|---|
| SQLite | 72 | 0 | 4 |
| PostgreSQL | 114 | 0 | 9 |

SQLite was run again after the review, and PostgreSQL before it. The skipped ones are opt-in or need another database. CI
runs these two as well as MariaDB and MySQL.
