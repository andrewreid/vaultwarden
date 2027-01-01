# JOB-02 Scheduler and JobStore

The scheduled jobs are now behind two interfaces: a clock, and a `JobStore` that says which process does a run. The only
store is the local one, which does what the server did before. Work package
[JOB-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Background-Jobs#job-02-extract-a-scheduler-interface-and-local-jobstore),
after [JOB-01](JOB-01-schedule-inventory.md) and under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

**Nothing changes for a standalone server.** There is no new setting, table, migration, dependency or output, and the
fixtures of JOB-01 pass unchanged.

## Parts

All of it is in [`src/jobs.rs`](../../src/jobs.rs), and its tests in [`src/jobs/tests.rs`](../../src/jobs/tests.rs).

| Part | What it does |
|---|---|
| `schedule_jobs` | The entry point, called at the same place in `main` as before. Puts the parts below together |
| `Job` | The ten jobs, their order, when each is turned on, and the handler of each |
| `Scheduler` | Tells at each tick which jobs are due, and starts their runs |
| `start` | The thread `job-scheduler`, its runtime, and the poll interval. With an interval of 0 it logs `Job scheduler disabled.` and drops everything |
| `execute` | One run: claim, handler, then `complete` or `fail` |
| `JobStore`, `LocalJobStore` | The contract below, and the store of a standalone server |
| `Clock`, `SystemClock` | The time and the sleep of the scheduler |
| `now` | The time that a handler goes by to tell what is due |

`job_scheduler_ng` still parses the schedules. Its own scheduler reads the system clock and can't be given another, so
`ScheduledJob::due` takes its place, with the same rule: the first occurrence after the last tick, if it isn't later
than now.

The ten places where a handler, or the query behind it, asks what is due now call `jobs::now()` instead of `Utc::now()`.
Outside of tests that is the same. Nothing else in the handlers changes. Seven of these places are in `src/db/models`, as
that is where those jobs compare dates.

## The contract

A **run** is a job, the UTC time in its schedule that it is for, and optionally a part of the work. A **claim** is the
right to do a run. It carries a **generation**, which is how a store tells the current holder from an earlier one.

| Operation | Every store | In addition, a store that declares `Fenced` | `LocalJobStore` |
|---|---|---|---|
| `claim(run)` | Returns a claim, or `None` if the run isn't for this process. A run only starts with a claim | Creates the run if it is new. Grants it to one process, and commits that before it returns. Returns `None` while another holds it, and once it is completed | Always grants it, with generation 1, even if the same run is held or done |
| `renew(claim)` | Extends the claim and keeps its generation | The claim lasts for a full lease from now, by database time. `Stale` if it has expired or was taken over | Does nothing. Its claims don't expire |
| `complete(claim)` | Ends the run. It isn't done again | Checks owner, generation and expiry in the transaction that records it. `Stale` if any is off | Does nothing |
| `fail(claim)` | Ends the run without success. The store decides whether it is tried again | As `complete`. If it is tried again, `recover` returns it | Does nothing. The run is not tried again |
| `recover(job)` | Takes over one run of this job that has to be done again, or returns `None` | One whose claim has expired, or that failed and is to be retried. Returns it with a higher generation, after which every operation on the earlier claim is `Stale` | Always `None`. It doesn't know of runs that were lost |
| `capabilities()` | What the store guarantees beyond the second column | At least `Durable`, `Shared`, `Conditional` and `Fenced` in an HA profile | `&[]` |

**The local store promises no exclusion.** It keeps nothing, so two processes on the same database both get every run.
Only the operator can prevent that, as today: run one process, or set `JOB_POLL_INTERVAL_MS=0` on the others.

`complete` and `fail` take the claim by value, so a run can't be ended twice. `recover` returns one run at a time because
a lease starts when it is granted: a process is only to take what it can start. It is asked for one job, so that a process
never gets a run of a job that it has turned off.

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
| `Unavailable` | Nothing was done | No new run. A claim lasts until the time that it had |
| `Stale` | The claim isn't current | Stop: no more durable work, and nothing sent |
| `Ambiguous` | It may have been done or not | After `claim`: don't run. If it was granted, it expires and is recovered. After `renew`: count from the last renewal that is known to have worked. After `complete` or `fail`: leave it, as the run may be recovered and done again |

The local store returns none of these. So `execute` drops an error without logging it, and JOB-03 has to add that when it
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
| No thread and no job at a poll interval of 0 | `start` returns first | `a_poll_interval_of_zero_leaves_nothing_behind` |
| The poll interval is slept after each tick, and read each time | `start` | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Jobs start in their order | `Job::ALL` | `jobs_start_in_their_order` |
| An empty schedule, `_ENABLE_DUO` and the event settings turn a job off | `Job::schedule` | `jobs_are_turned_off_by_their_schedule_or_feature`, `all_jobs_but_the_event_cleanup_are_on_by_default` |
| A panic ends only its run, and no run is retried | `execute`, `LocalJobStore` | `a_run_is_claimed_first_and_ended_once`, `local_store_promises_no_exclusion_and_keeps_nothing` |
| The log target of `Job scheduler disabled.` is `vaultwarden` | `target:` in `start` | [`tests/provider_startup.rs`](../../tests/provider_startup.rs) |

## What the controlled clock adds

- **Nothing starts late with the jobs off.** JOB-01 could only watch for 5.25 s, so a scheduler that says that it is
  disabled and starts after 5.75 s passed. The test hands `start` a clock, a store and a handler that each hold a channel,
  and finds all of these closed when it returns. Nothing is left that could start a run, however long one waits. This
  covers `start`. `schedule_jobs` only builds the parts and calls it.
- **Limits to the millisecond.** Each of the ten handlers runs on a real SQLite database, with a row one millisecond before
  its limit, one at it and one after it. Duo contexts are dated in seconds, so there it is a second. The eight cleanup jobs
  leave a row that is exactly at its limit. A grant is given at its deadline, and a reminder is sent from exactly a day
  before it, or after the last one, until right before the deadline.
- **A clock that is set.** If it goes back, nothing runs until it passes an occurrence again, which then runs once more. If
  it goes forward, what it skips runs once.
- **The default schedules over a day**, at the default poll interval: 24 runs of each hourly job, 1440 of each that runs
  every minute and one of each daily job, all at their minute and less than one interval late.

### Changes that the tests have to notice

Each was made on its own, and `cargo test jobs::` run. The build without a change passed.

| Change | Failing tests |
|---|---|
| Run each job at the first tick | 10, among them `nothing_runs_at_the_start` |
| Wait for each run to end before the next tick | `the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run` |
| Run once for each missed occurrence | `several_missed_occurrences_run_once` |
| With a poll interval of 0, log that the jobs are disabled and tick after 5.75 s | `a_poll_interval_of_zero_leaves_nothing_behind` |
| Evaluate schedules in the local timezone | `default_schedules_over_a_day`, which sets `TZ`. 3 more on a machine whose own timezone is half an hour off |
| Only run what is due before now, not at it | 6, among them `a_run_is_due_from_its_time_on_and_only_once` |
| Skip ticks while the clock is behind the last one | `a_clock_that_goes_back_repeats_what_it_passes_again` |
| Start jobs in the reverse order | `jobs_start_in_their_order` |
| Swap the two emergency jobs in `Job::scheduled` | `default_schedules_over_a_day` and the two on which jobs are on |
| Don't end the claim of a run that panics | `a_run_is_claimed_first_and_ended_once` |
| Complete a run that failed | the same |
| Run without a claim | `nothing_runs_without_a_claim` |
| Let the handlers read the system clock | `handlers_go_by_the_controlled_clock_to_the_millisecond` |
| Declare `Conditional` for the local store | `local_store_promises_no_exclusion_and_keeps_nothing` |

## For the next packages

- **JOB-03**
  - `Run::occurrence` is the first one since the last tick **of this process**. That is enough here. Two replicas that tick
    at different times can name different occurrences for the same missed stretch, and would both get a run. Derive it from
    the persisted cursor.
  - `Job` has no persisted name yet. Give each one that doesn't change when the code does.
  - Call `renew` and `recover`, which nothing does so far, log what the store returns as an error, and remove the
    `allow(dead_code)` from what is then used.
  - Run `follows_the_contract` for the new store, and add tests for what it guarantees beyond that.
  - Handlers still go by the clock of the process, see JOB-01. `jobs::now()` is the one place to change that.
- **JOB-04**: the check inside the transactions of the handlers, and the stop at 50 s.
- **JOB-05**: handlers that return their outcome, retries, and timeouts before reminders. `Job::ALL` only orders their start.

## Acceptance criteria

| Criterion | Evidence |
|---|---|
| Existing scheduling and handler behavior passes the fixtures with one process and no new tables | [Results](#results). The fixtures and migrations are unchanged |
| Define claims, renewals, completion, failure and recovery | [The contract](#the-contract), the trait `JobStore`, and `follows_the_contract`, which each later store has to pass as well |
| Local mode advertises no distributed exclusion guarantee | `LocalJobStore::capabilities` is `&[]`, and the test above shows that it grants the same run twice |

### Results

On macOS 27.3 (arm64) with Node.js 24.15.0, a `dev` build of `sqlite,mysql,postgresql`, and the whole baseline.

| Database | Passed | Failed | Skipped |
|---|---|---|---|
| SQLite | 72 | 0 | 4 |
| PostgreSQL | 114 | 0 | 9 |

The skipped ones are opt-in or need another database. CI runs these two as well as MariaDB and MySQL.
