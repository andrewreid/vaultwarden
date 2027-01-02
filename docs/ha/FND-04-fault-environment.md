# FND-04 · Repeatable fault test environment

[FND-04](https://github.com/andrewreid/vaultwarden/wiki/HA-Foundations#fnd-04-build-a-repeatable-fault-test-environment)
runs isolated drills against two real Vaultwarden processes. The results describe current behavior for the HA campaign.

## Run it

Run this command on Linux or macOS with Node.js 24 and the Vaultwarden Rust/PostgreSQL build prerequisites.
Linux also needs OpenSSL 3 or later for the HTTPS push fixture.

```sh
tools/fault-environment/run.sh
```

[FND-03](FND-03-standalone-baseline.md#running-the-baseline) describes runtime selection and resource settings.
Use a running Apple container system on macOS, or a Docker daemon with a locally reachable published port.
The two Vaultwarden processes run on the host that invokes the harness. A Docker run pins its context and
records it in the timeline.

On Linux, the two children trust a per-run HTTPS root via `SSL_CERT_FILE`. The native macOS HTTP client uses
the system trust store, so the lab skips push enrollment, the push-token corruption witness and the relay rejection
check. The mail and file checks in the mixed service drill still run. Run the lab on Linux for the full push coverage.

- `run.sh shared-storage` runs the [FIL-02](FIL-02-shared-storage.md) suite instead of these drills. `VW_FAULT_FILES_A` and
  `VW_FAULT_FILES_B` name two mounts of one file system for it, for example of an NFS export. `real-store.sh` runs it
  on a real S3 server.
- `run.sh auth-state` runs the suite of [IAM-03](IAM-03-authentication-state-store.md#on-another-replica) instead of these drills.
- `VW_BASELINE_BIN=/absolute/path/to/vaultwarden` reuses a previously built PostgreSQL binary.
- `VW_FAULT_STORAGE=s3` uses the S3 stub. A supplied binary must include `s3`. The runner adds that feature to its own build in this mode.
- `VW_FAULT_EVIDENCE_DIR=/path/to/output` keeps a uniquely named directory with the JSON Lines ledgers, timeline
  and allowlisted server log messages. By default the runner removes this directory after success and prints its
  location on failure. CI uploads the `fault-evidence` artifact even when a drill fails. The logs omit request paths,
  SQL, free-form errors and payloads.
- `CARGO_PROFILE_DEV_DEBUG=0` reduces the build footprint. The suites use Node.js built-ins and install no JavaScript packages.
- Automatic builds use `target/fault-environment/local` or `target/fault-environment/s3`, with `CARGO_TARGET_DIR`
  as an optional parent instead of `target`. These paths keep concurrent baseline and fault builds from
  replacing each other's executable.

CI uses a sibling workflow, so the standalone baseline keeps its existing build features and four-backend matrix.
The fault job builds `postgresql,s3` once and runs the drills and the shared storage suite in both storage modes, the authentication state suite, the ledger regression tests, ShellCheck
and the Compose interrupt regression. To repeat the 12 interrupted starts with a prebuilt binary, run
`VW_BASELINE_BIN=/absolute/path/to/vaultwarden node --test tools/fault-environment/interrupt.test.mjs`.

## Topology and routing

A and B use the same binary, PostgreSQL 18.7 container, shared local data directory and canonical `DOMAIN`.
A completes startup first, creating the schema and the shared RSA key. Each replica has a separate HTTP listener,
temporary upload directory and connection pool. By default attachment and Send bytes are shared on disk. S3 mode
uses two prefixes on a loopback signed-request stub for those bytes and keeps keys and config on disk.

SMTP records each synthetic envelope and message. The HTTPS push stub implements the identity token endpoint and
relay registration, deletion and send endpoints. It records submissions and responds locally. The fixture uses
synthetic accounts, installation credentials and file contents. The application environment is built from the
baseline's allowlist plus explicit fixture settings. All listeners and the published database port use loopback.
PostgreSQL uses the FND-03 Compose manifests and a unique `vw-fault-*` name. A loopback TCP forwarder keeps
the replicas' endpoint stable when the published port changes on restart.

The replicas use `DATABASE_TIMEOUT=2` seconds for pool acquisition (the default is 30),
`DATABASE_MAX_CONNS=4`, a libpq `connect_timeout=2` seconds and `ROCKET_WORKERS=2`. The short deadlines keep
probes bounded during outages. The pool and worker settings keep resource usage predictable as projects run
concurrently. Pool recovery timings start after PostgreSQL has answered the readiness query and describe this
lab configuration.

`Lab.call("A", method, path, options)` and `Lab.call("B", …)` select the listener for each call. When an attachment
link advertises the canonical origin, the test preserves the path and query and chooses the receiving listener.
For the FND-03 client fixtures, set `VW_BASELINE_URL` to that listener and `VW_BASELINE_DOMAIN` to the canonical
origin when they differ. The latter normalizes advertised links in snapshots. The drill runs the existing
read-only `server information` fixture on both listeners. It uses FND-03's recorder, devices, encrypted fixture
values and SignalR client throughout.

The lab shuts down both processes, closes stub sockets, removes database resources, and removes runtime
data on ordinary exit, failure, SIGHUP, SIGINT or SIGTERM. Runtime commands run in separate process groups.
Cleanup waits for startup to settle and checks for resources by Compose project label or Apple container name.
After an uncatchable kill, use `container rm --force <run-project>` for Apple or
`docker compose --project-name <run-project> down --volumes` with the FND-03 Compose files for Docker.
The timeline records the run's exact name.

## Fault primitives

| Boundary | Primitive | Evidence and bounds |
| --- | --- | --- |
| App process | `replicaFault(replica, "stop" / "kill" / "pause" / "resume" / "restart")` | SIGTERM with SIGKILL fallback, SIGKILL, SIGSTOP, SIGCONT and relaunch at the same address. Pause and resume wait for the corresponding process state before logging. Startup waits for a real `/alive` response. |
| PostgreSQL | `db.stop()`, `db.crash()`, `db.restart()`, `db.pause()`, `db.resume()` | Stop is graceful. Crash sends SIGKILL and checks for exit 137. Start preserves database files and the forwarder picks up the published port. Readiness uses bounded TCP SQL probes. Docker freezes the container. On Apple, SIGSTOP freezes the postmaster and its guest processes, and SIGCONT resumes them. The drill checks that both pools stall, a new TCP connection gets no PostgreSQL response, and an in-flight write stays pending until resume. These controls record completion in the timeline. |
| PostgreSQL backends | `db.holdBackend(pid)` / `db.releaseBackend()`, `db.beginStop()`, `db.backendsExited(pids)`, `db.recover()` | `holdBackend` sends SIGSTOP and returns once `/proc` shows the process stopped. It keeps its locks, also while PostgreSQL shuts down, which fixes the order in which sessions end. `beginStop` sends the fast shutdown signal from inside the container, so that the backend can still be released, and `db.stop()` finishes the shutdown. `backendsExited` watches the processes, since PostgreSQL accepts no new session to ask. Both waits have a 5 second deadline that fails the drill. `recover` releases a held backend and restarts a stopped PostgreSQL after a drill that failed part way. |
| PostgreSQL sessions | `db.terminateSessions()`, `db.readOnly(true / false)` | Terminate active sessions labeled for A/B. Toggle the database default and retire existing sessions so new sessions inherit it. The observer connection is explicitly read/write. |
| Mail and push | `serviceFault("smtp" / "push", mode)` | `ok`, `fail` or `hang` at submission. SMTP responds with a DATA rejection or withholds its reply. Push returns HTTP 503 or withholds its response. In-flight requests have deadlines and cleanup closes their sockets. |
| Files | `blockLocalAttachment(cipher)` / `unblockLocalAttachment()` or `serviceFault("s3", mode)` | A regular file in the expected per-cipher directory path forces a real filesystem write error. S3 supports `ok`, `fail` with HTTP 403, and `hang`. It checks that the requests use the fixture's signing scope and credentials, including presigned downloads. |

Both job schedulers run under their regular configuration unless a drill explicitly changes it. A test that
needs one scheduler can use `lab.replicaFault("B", "restart", { JOB_POLL_INTERVAL_MS: "0" })`.

## Off-system ledger

Each scenario has a separate append-only JSON Lines file under the load generator's evidence directory, outside
the application data, database and file stub. The load generator writes and syncs each offer and then each
attempt before dispatch. Each record carries a UTC timestamp and a monotonic elapsed time. The sequence joins
the offer, attempt and response. The attempt carries the replica, operation kind, actor and synthetic state
marker. The response carries the classification input, status and content digests where applicable. Cipher witnesses
cover the returned content, revision and trash state, and the backing SQL payload. Account and device witnesses hash
the persisted credentials, keys or token fields. Attachment reservations hash the exact key, size and name. Attachment
reservations and uploads are separate operations. Uploads carry a SHA-256 of the synthetic bytes, and reconciliation
downloads the bytes through the supported path. The fixture records account, device, cipher, invite, upload and
config writes. Fault controls and the test-only database deletion are recorded as drill events or separate controls.

`Lab.call` counts offered writes separately and requires an associated ledger before dispatch. The reconciler reads
the file back from disk, checks that the nonzero seal count matches unique offer, attempt and response records,
and probes the authoritative state. Incomplete or malformed evidence, unavailable authoritative state, an acknowledged
loss or a partial effect fails the drill. A complete non-2xx application reply is a rejection. HTTP 502, 503 and 504,
transport errors and read deadlines without a complete response are ambiguous. A rejected operation whose effect
survives fails the drill unless the effect is explicitly expected.

An error reply does not prove that nothing was written. A request that commits and then loses the database can answer
an error while its effect is there. The ledger names this `rejected-but-present`, never `rejected-and-absent`. It fails
the drill, unless the drill produced that order on purpose and marked the operation `expectedRejection`, which the
report repeats next to the classification.

| Durable response | Authoritative effect present | Authoritative effect absent |
| --- | --- | --- |
| Acknowledged | `acknowledged-and-present` | `acknowledged-and-LOST` |
| Rejected | `rejected-but-present` | `rejected-and-absent` |
| Ambiguous, no response | `ambiguous-present` | `ambiguous-absent` |

For a compound operation whose probes show only part of the expected state, the result is `partial-effect`,
regardless of response class. A missing outcome record is a ledger gap, even if state can be recovered.

Serialize operations on the same object within a ledger. A later acknowledgement supersedes earlier responses for
that object. An acknowledged permanent delete requires absence. A later ambiguous operation can explain a change if
its own expected effect matches the recovered state. The reconciler checks the latest durable acknowledgement and
those later possibilities together. It reports earlier superseded entries explicitly.

For OBS-01, a success received by the generator but lost before its response record is durably synced
is **unverified**. The same rule applies when the generator crashed and cannot establish whether a success was
received. It fails reconciliation as a missing outcome or missing seal. If state is later compared, its presence
alone establishes an effect without proving receipt of an acknowledgement. The harness counts acknowledged loss
only from durable acknowledgements, and never replays an ambiguous operation automatically. The negative controls
remove an attempt, a response and the seal independently and require each case to fail.

## Drills and findings

Both storage runs passed locally on Linux arm64 in Colima, with Rust 1.100.1, a single `postgresql,s3` build,
PostgreSQL 18.7 and Node.js 24.24.0. Each review run passed all ten drills in about 30 seconds. Twelve starts
interrupted during Compose startup exited with status 130 and left no project containers, networks or volumes.

| Scenario | Evidence and owning package |
| --- | --- |
| Write on A, read on B | Both fixtures reach the chosen listener. A new cipher is immediately visible on B at its acknowledged revision. Deliberately deleting a separately acknowledged cipher makes reconciliation report `acknowledged-and-LOST`. **DB-06** can extend this to compound writes. |
| Content and history controls | Deliberately corrupting the cipher payload or trash state, account password or key, device name or push token, or attachment key, size or bytes fails reconciliation. A healthy update and permanent delete supersede their creates. Reverting the update and reintroducing the deleted row both fail. |
| Kill A mid-workload | An exclusive lock on `attachments` stops A after its SQL commit, while it reads what it replies with, so the interrupted write is ambiguous and present by construction. B writes while A is down, and all acknowledged writes survive. **DB-05/06** own faults at the commit boundary. |
| Restart or crash PostgreSQL | A table lock proves that both writers are blocked before graceful stop. The session that holds the lock is stopped with SIGSTOP before the shutdown, and stays stopped until both blocked sessions have exited, so neither write can commit. Both replicas must answer the exact temporary 503 response. Direct SQL proves absent rows and unchanged revisions before retry; the ledger retains ambiguity until recovery retries reconcile them as `ambiguous-superseded`. A second drill makes this one fail after the holder has stopped and after the shutdown has begun, then checks that writes through both replicas succeed. Without this, PostgreSQL ends all sessions at once, and a lock holder that ends first lets a blocked insert commit before its session ends. Both pools recover and write after TCP readiness. A separate SIGKILL drill with PostgreSQL's default `synchronous_commit=on` checks acknowledged writes across crash recovery. It does not qualify unsafe commit settings or a loss of the storage device. **DB-07** owns writer replacement and pool qualification. |
| Lose the database during a cipher create | A lock on `favorites` holds a create on A after its cipher insert and before COMMIT. Terminating A's session rolls back the cipher and its revision. DB-06 returns the exact temporary 503 response. Direct SQL proves rollback before retry; the ledger retains ambiguity and then records `ambiguous-superseded`. **DB-04** reaches the transaction target for this write. |
| Fail mail, push and files | A rejected SMTP DATA causes the admin invite to fail without a user row. A push relay rejection leaves the acknowledged cipher committed, with a submission recorded at the stub. A failed attachment PUT leaves its acknowledged metadata reservation and no bytes. A successful control reserves through A, uploads through B and downloads matching bytes through A. **BUS-03/04** and **FIL-02/03** own distributed delivery and incomplete upload handling. |
| No shared bus | The replicas run with the default local bus. A's socket sees the edit and B's socket receives a local B marker. B receives no A update through the marker and another 3 seconds of listening. The same assertion rejects the A event when fed the origin frames. [BUS-04](BUS-04-forward-committed-events.md) runs the same replicas with the PostgreSQL bus, where B receives A's committed update. |
| Pause, terminate sessions and make PostgreSQL read-only | Paused PostgreSQL stalls both database-backed clients and a write already in flight. A fresh TCP observer gets no PostgreSQL response during the freeze. After session termination, a fresh read-only session serves sync and rejects a write. When A is paused, B still serves sync. Writes resume when writable sessions are restored. **DB-07** can reuse these controls and **JOB-04** can pause an old worker across a lease deadline. |
| Jobs and config | Both schedulers run Send purge when the schedule is accelerated for observation, demonstrating independent execution. The drill does not quantify duplicate external effects. Setting signup policy through A changes its live policy, while B retains the old value until restarted from the shared JSON. After both restart, all measured ledgers are compared again. **JOB-04** and **CFG-08/09** own coordinated execution and activation. |

## Scope and remaining evidence

[DB-07](DB-07-writer-changes.md) adds a separate `writer-changes.test.mjs` suite: two real PostgreSQL postmasters,
synchronous streaming replication, one writer endpoint, controlled promotion/demotion and an explicitly unsafe
split-brain control. It uses the deployment pool through a test-only server entry point. The original default suite
below continues using one PostgreSQL server and standalone startup.

This is one host and one database authority. It exercises stop/start, session breakage, stalling and operation-level
dependency failures. It has no independent network failure domains, asymmetric partitions, latency/loss shaping,
database promotion, concurrent startup migration case or durable S3 replication. The in-memory S3 double survives
application or database restart within a run. Since [FIL-02](FIL-02-shared-storage.md)
it validates signatures and supports LIST, multipart uploads and conditional writes. It does not imitate all
S3 APIs or qualify a provider. Local folder mode injects a write error. Use S3 mode for a hung file RPC. Mail and push submissions stay in the stub records for now.
Their operation-ledger evidence belongs to **JOB-04/BUS-03**. Shared helper consolidation can follow the separate
baseline extensions.

| Follow-up | Remaining evidence |
| --- | --- |
| DB-07 and LAB-01 | Persist the received acknowledgement before collecting its SQL witness. If PostgreSQL dies in between today, the missing response record makes the outcome unverified. |
| DB-06 (closed) | DB-04 made cipher create transactional. DB-06 extends compound boundaries and reuses IAM-04 temporary 503 classification; fault probes now prove rollback and unchanged revision before retry. Uncertain commit responses remain ambiguous. |
| DB-06 | Key cipher history by cipher ID. The current name marker cannot follow a rename, and the ledger has no trash or restore operation model. |
| IAM-05 | Check the full intended state when a registration or login response is ambiguous. Those probes currently establish row presence. |
| JOB-04 | The deletion probe of these drills checks the cipher SQL row. The [FIL-02](FIL-02-shared-storage.md) suite also checks attachment rows and bytes. |

LAB-01 can move the replicas, clients and dependencies into separate network namespaces or hosts, add a proxy
or traffic control per link, and have the same client-side ledger observe the replicated database and shared file
service across failover. The CI drills exercise current behavior on a synthetic workload. Their single-fault
timings are diagnostics. FND-02's workload, measurement windows, repetitions and thresholds need separate qualification.

| FND-04 acceptance clause | Reproducible evidence |
| --- | --- |
| Start two processes on one PostgreSQL database with controlled mail, push and files | The timeline records both replica addresses and PostgreSQL version. Enrollment records a mobile registration. The service-faults ledger reconciles SMTP, push and file outcomes for the selected storage mode. |
| Route calls to a chosen replica | Both directed FND-03 fixture invocations, A-to-B cipher read, B upload with A download, and same- and cross-replica WebSocket controls. |
| Interrupt a dependency and reconcile after restart | SQL-lock and in-flight push barriers, per-pool recovery events, and the `postgres-restart` and `kill-a` ledger comparisons. The final comparison repeats all prior checks after both replicas restart. |
| Fail on lost acknowledgements and missing ledger records | `negative-control-detected`, `deliberate-gap-detected` and `deliberate-untracked-write-blocked` events in the artifact. They cover corruption, reversion, reappearance, lost acknowledgements and missing evidence. |
