# OBS-01 · Measurements and incident evidence

[Objectives](FND-02-service-objectives.md) · [Failure contracts](FND-01-failure-contracts.md) · [Operations](https://github.com/andrewreid/vaultwarden/wiki/HA-Operations#obs-01-define-measurements-and-incident-evidence) · [Release gates](https://github.com/andrewreid/vaultwarden/wiki/HA-Release-Gates)

FND-02 is the authority for applicability, start and stop instants, thresholds, workload and pending owner approval; this mapping does not approve or change them. A missing, unverified or unapproved applicable result blocks the claim. P0 is a baseline comparison, not an HA claim. Run the specified steady workload with mutations in progress, synchronized drill clock and five repetitions per profile and fault; every repetition must pass. Record clock offsets and uncertainty, including the authority clock and its allowance, before comparing events. Preserve missing or incomparable timestamps as unverified, not zero.

## Existing observations

Source checked at `c130e031e2e730a2a438b8faf0f28a8ff7b4235b4d9e99f96d2a7a909aa843d`. These are partial observations, not evidence that any HA objective passes.

| Current behaviour | Implication |
| --- | --- |
| GET and HEAD `/alive` acquire a database connection; GET returns the current time ([web.rs:240](../../src/api/web.rs#L240)). | This is not proof of writer authority, file access or operation-specific readiness. |
| Admin diagnostics requires an admin token and a DB connection; it reports release, DB type/version, config-file status and server time among other fields ([admin.rs:805](../../src/api/admin.rs#L805), [admin.rs:839](../../src/api/admin.rs#L839)). | Useful local context; fleet revision, fencing and end-to-end evidence still need measurement. Treat diagnostics output as potentially sensitive and sanitize before retention. |
| Logging goes to stdout and optionally a file; SQL query logging defaults off and SMTP debug can disclose sensitive information ([main.rs:281](../../src/main.rs#L281), [main.rs:317](../../src/main.rs#L317), [main.rs:338](../../src/main.rs#L338)). | Logs alone are neither a complete ledger nor automatically safe evidence. |
| Pool acquisition waits on a semaphore and then on the pool, each with the configured timeout ([db/mod.rs:225](../../src/db/mod.rs#L225), [db/mod.rs:249](../../src/db/mod.rs#L249)). | Existing timeout errors do not establish total wait or the HA fast-failure deadline. |
| Authenticated and anonymous socket subscriptions are held in process-local maps; ping and timeout constants exist ([notifications.rs:31](../../src/api/notifications.rs#L31), [notifications.rs:48](../../src/api/notifications.rs#L48), [notifications.rs:241](../../src/api/notifications.rs#L241)). | Client receipt and recovery across replicas must be observed independently. |
| Each enabled process starts a local scheduler; zero poll interval disables it ([main.rs:653](../../src/main.rs#L653), [main.rs:754](../../src/main.rs#L754)). | Local scheduling does not itself provide the durable ownership evidence required below. |

## Measurement map

Each row names the evidence item, observation point and action. `Add` means the listed owner must provide the underlying observation or drill evidence; OBS-02 must make operational gaps actionable, without prescribing its implementation. Current application observations above are partial; no row should be treated as an existing complete HA signal. LAB-01 supplies the single-site profile and LAB-02 the multisite profiles; the relevant drill packages execute each exercise. Other listed packages own their domain evidence. The exact threshold is the linked FND-02 row for the selected profile, fault and mode, including its applicability and exceptions.

| Objective / evidence item | Signal and observation point; availability / owner | Pass / fail; operator action on failure |
| --- | --- | --- |
| SQL RPO | Client acknowledgement ledger and recovered authoritative database history, including old writer; Add: DB-07, LAB-02. | Compare each acknowledged write with the verified recovery point; zero missing or the applicable FND-02 window, later losses listed. Unverified fails. Stop promotion or record the required loss decision and withhold the claim. |
| File RPO | Client upload/delete ledger, SQL references and exact object versions/checksums at storage; Add: FIL-05, LAB-02. | Verify expected readable versions, deletes, flagged rows and quarantined orphans against the applicable zero/window target. Unverified fails. Stop promotion and reconcile. |
| Withdraw | Fault and route, last socket closure and first refusal at affected ingress and replica, including an inside-side client probe; Add: AVL-04, NET-01. | Meet the applicable withdrawal deadline; X requests fail retryably within 5 s. Withdraw admission and investigate any late service. |
| Zero escape | Controller D, clock allowance, B and fencing confirmation; affected-side client responses, old SQL sessions, old writer history, storage upload completions, worker effects and mail/push doubles; Add: DB-07, AVL-04, FIL-05, JOB-04, LAB-02. | From B, zero live responses, commits, completions, job effects or new submissions; promotion only after D plus allowance or positive fencing. Exercise in-flight sync, SQL session, upload with old credentials and worker, including both asymmetric cuts. Separate pre-B accepted relay submissions delivered later. Fence and preserve both histories if violated. |
| API restore | Public ingress/client real operation and read-back per applicable column, response and timestamp; Add: LAB-02, AVL-03. | First 30 s window at 1 probe/s per column with ≥ 99% success starts by the row deadline; managed Config remains refused. Keep admission withdrawn or degraded and diagnose dependencies. |
| WS upgrade readiness | Client upgrades on authenticated and anonymous hubs; Add: BUS-05, LAB-02. | Both succeed by row deadline. Keep affected capability degraded and investigate. |
| WS fresh hint | Client receives hint for fresh committed write where Write is S; Add: BUS-05. | Receipt by row WS deadline. Diagnose delivery and sync. |
| WS degraded | Client sockets, upgrades and same-replica hints; replica degraded status; Add: BUS-05, OBS-02. | Admitted replicas retain sockets and upgrades, status visible within 10 s, and local hints arrive where Write is S; lost/withdrawn sockets are assessed by readiness and N3. Investigate missing status or delivery. |
| Push restore | Client commit and push relay double submission; Add: BUS-05, LAB-02. | Exactly one fresh eligible submission by row deadline. Diagnose transport and suppress duplicate submissions. |
| Blocked commits | Public client Read, existing Bytes and mutation probes; operator declaration and database acknowledgements; Add: DB-07, AVL-04. | Reads and existing Bytes uninterrupted; zero acknowledged mutations before declaration. Fence unsafe writes and investigate. |
| Strict rule restored | Controller copy durability/lag and client ledger, plus declaration confirmation; Add: DB-07, FIL-05. | Strict acknowledgement within 60 s of qualifying remote copy at zero lag, no failed requests, confirmation recorded. Keep declared state and investigate. |
| Single-site declaration | Operator record, controller verified joint recovery point and client ledger; Add: LAB-02. | Complete FND-02 declaration precedes first acknowledgement, which is within 15 min of fault. Stop mutations if record or prerequisites are absent. |
| Re-entry | Controller link/dependency recovery, fleet admission and database job claims; Add: AVL-04, JOB-06, OBS-02. | Admission within row target, A7 first, zero claims before admission and fresh claims after. Keep returned side fenced. |
| Backup rebuild | Isolated restore, client opens expected synthetic items and checks permissions; SQL and storage against ledger; Add: LAB-02, FIL-05. | Within 4 h and applicable SQL/file backup windows. Stop release claim and repair backup or restore procedure. |
| N1 | Editor acknowledgement and intended client frame on another replica/site; Add: BUS-05, LAB-02. | p95 ≤ 1 s, p99 ≤ 3 s, ≥ 99.9% fault-free receipt; earlier frames count as 0 s. Diagnose gap or delivery. |
| N2 | Transport return, each replica resubscription and every connected client's fixed revision R; Add: BUS-05. | All resubscribe ≤ 30 s and all hold R ≤ 60 s. Mark degraded and recover subscriptions/sync. |
| N3 | Client socket loss, WS restore and client holding R, with NET-01 client timings; Add: BUS-05, NET-01. | Every client holds R ≤ 420 s from later start. Investigate client recovery. |
| N4 | Approver acknowledgement, requester's next poll and client state across replicas; Add: BUS-05. | First poll approved, socket per N1, gap recovery ≤ 60 s. Investigate authoritative approval and sync. |
| N5 | Client frames and push relay double, correlated to committed, self-originated and rolled-back changes; Add: BUS-05. | At most one origin push per eligible commit, zero acting-device frames and zero rollback frames/pushes. Stop duplicate or stray effects and investigate. |
| J0 | Database job lease, renewal attempts and worker durable/external effects, authority B; Add: JOB-04, JOB-06. | Lease 60 s; attempts at 20 and 40 s; stop at min(B, last renewal + 50 s). Fence worker on violation. |
| J1 | Fault and database job claim identity, worker and generation; Add: JOB-06. | Higher-generation claim ≤ 120 s. Investigate stalled ownership. |
| J2 | Authority change, eligibility and database claims/effects; Add: JOB-06. | Old claims grant nothing after change; higher-generation first claim ≤ 60 s after eligibility and within applicable fault deadline. Fence stale workers. |
| J3 | Paused/resumed old worker, database progress/completion/handler writes and mail/push doubles; Add: JOB-04, JOB-06. | Zero accepted effects from superseded generation and zero external submissions after its stop deadline. Fence and investigate. |
| J4 | Scheduled instant and database claim by job, instant and partition; Add: JOB-06. | Claim ≤ 60 s and exactly one run per identity. Investigate stalled or duplicate jobs. |
| J5 | Outage end, job-store run history and emergency timeout/reminder ordering; Add: JOB-05, JOB-06. | At most one cleanup catch-up and timeout evaluation before reminders. Stop unsafe repeats and inspect external effects. |
| A1 | Replica last successful active-revision verification, age and admitted operations; Add: AVL-05, OBS-02. | Fence every column after 120 s without verification. Withdraw stale replica. |
| A2 | Replica verification times on startup, reconnect and periodic pulls; Add: CFG-10, OBS-02. | Pull every 30 s and at startup/reconnect. Investigate missed pulls and fence per A1. |
| A3 | Configuration store publication/activation, fleet preparation/drain and applied revisions, client login and job probes; Add: CFG-10, AVL-05, OBS-02. | Prepared or drained before activation ≤ 120 s after publication; zero superseded restrictions after activation; all admitted report active ≤ 60 s later. Drain mismatches and halt rollout. |
| A4 | Replica verification, original expiry across restart and admission probe; Add: AVL-05. | Age/expiry survive restart and zero admissions on expired policy. Withdraw replica. |
| A5 | Controller intended managed release, replica applied release, non-secret restriction comparison and client/job probes; Add: CFG-10, OBS-02. | Compatible overlap ≤ 10 min; incompatible overlap zero, planned interruption ≤ 60 s; no mismatched admissions outside declared rollout. Drain old replicas/workers. |
| A6 | Client/replica historical-view admission and configuration; Add: ISO-01. | Disabled, age 0 until a separate approved REL-05 decision. Disable any unintended viewing. |
| A7 | Returning replica/site verification and first admission; Add: AVL-05. | Current revision/release verified before every admission, including short outages. Keep side fenced. |
| Latency | Ingress timestamps and outcomes per class, cohort and site; storage for direct downloads; Add: LAB-02, FIL-05. | FND-02 p95/p99 budget and ≥ 99.9% success, with specified peak/surge and post-loss rules. Investigate saturation or qualify a narrower topology. |
| P0 comparison | Same-host baseline and candidate ingress latency and start-to-ready; Add: LAB-01. | p95 and start ≤ 1.10×, p99 ≤ 1.15× baseline. Investigate regression before compatibility claim. |

## Operational signals and actions

These are requirements on OBS-02 to make actionable, with underlying signals supplied by the named owners. A threshold marked as diagnostic is not a new release target.

| Observation point and signal | Threshold / interpretation | Operator action; source owner |
| --- | --- | --- |
| Database/controller SQL lag, replay position and durable acknowledged point | Async steady p99 ≤ 5 s; promotion stops if lag or recovery point unverified; window per FND-02. | Stop promotion and establish history; DB-07. |
| Storage required copies, version/checksum and age of file replication | Applicable file RPO and copy rule; asynchronous window ≤ 15 min. Lag alone cannot prove a readable matching object. | Fence affected file operations and reconcile; FIL-05. |
| Controller authority holder, D, clock error, last successful check and positive fencing | Check lapse 15 s, boundary B and withdrawal ≤ 30 s; zero escape begins at B. | Withdraw and fence old sessions, credentials and workers; AVL-04 and DB-07. |
| Replica/database commit stall and pool acquisition wait, including semaphore and pool stages | X operations fail within 5 s including ≤ 2 s acquisition and ≤ 2 s cancellation/commit; P0 keeps its baseline. | Stop admission for affected operations and investigate database authority/capacity; DB-07 and AVL-03. |
| Controller intended vs replica applied revision; normalized non-secret global fingerprint separately from local settings, secret versions and signing identity | A1–A5, A7; mismatch is not inferred from allowed local differences. | Drain stale/incompatible replica and repair configuration; CFG-10. |
| Replica listener gap, resubscription and client convergence | N1–N4 and WS degraded thresholds. | Mark degraded, restore transport and verify sync; BUS-05. |
| Database job identity, owner, generation, renewal, expiry, progress and external submissions | J0–J5, lease 60 s; stalled progress is actionable but no extra duration is set here. | Fence stale worker and investigate missed or duplicated work; JOB-06. |
| Replica process health and operation-specific readiness at ingress | FND-01 cells and FND-02 withdrawal/restore rows, not `/alive` alone. | Route only eligible operations and inspect failed dependency; AVL-03. |
| Key mismatch, missing object, stalled job and missed notification | Each must produce an actionable, payload-free signal in the OBS-02 injection exercises. | Isolate affected capability, inspect owner evidence and reconcile; OBS-02. |

## Incident and drill record

| Field / artifact | Required content |
| --- | --- |
| Identity and scope | Incident/drill ID, isolated environment, operator and reviewer, gate and objective IDs, repetition, linked procedure, deployment profile, topology and placement, writer and failure domains, providers and durability mode, eligible/affected operations. |
| Reproducibility | Source commit, artifact/version and build flags including optional features, configuration revision/release and non-secret fingerprint, relevant local differences, client types/versions and NET-01 timing observations, workload/cohorts and baseline, test setup, commands or procedure, pre-existing failures separately. |
| Clock and timeline | UTC fault/cutoff T0, clock source, measured offsets/uncertainty, authority D, allowance, B and evidence of fencing, link cuts in both directions, declaration, promotion, transport/storage return, admission, rejoin and failback. Record actual starts/stops and failed or missing observations. |
| Operation ledger | Synthetic operation ID and class, actor/device pseudonym, attempt and response times, site/replica, attempted/acknowledged/ambiguous/rejected outcome, transaction or revision marker, object version and checksum where relevant, later delete, and recovered comparison. Keep retries linked; a lost response is ambiguous until persisted state is checked and must be wholly present or wholly absent. Do not count it as acknowledged loss or automatically replay it. |
| Fencing evidence | Preserve old writer and affected-side observations independently of promoted history: attempted and accepted commits, response/effect timestamps, open-session probes, in-flight uploads with old credentials, worker generation/effects, relay acceptance versus delivery, controller authority/fence records and clock uncertainty. Reconcile both histories before any rewind. If either is unavailable, zero loss/escape is unverified. |
| Results and decision | Per objective, thresholds and applicability, raw sanitized observations and derived calculations, SQL and file losses separately, exact missing/flagged/quarantined counts, pass/fail/unverified for each repetition, release decision and owner approval, residual limits and excluded combinations, links to evidence, rollback/restore procedure and any irreversible or repeated external effects. |
| Recovery and retention | Preserve both divergent histories before rewind, select a verified joint SQL/file point and document fencing, restore, rejoin and failback. Retain sanitized evidence and its integrity/provenance for the lifetime of the associated support claim and until superseded evidence and any incident hold permit disposal; record custodian and retention decision. OBS-03 owns the operational retention policy decision. |
| Redaction and access | Use synthetic accounts and synthetic object identifiers. Exclude secrets, credentials, vault/item contents, tokens, signed URLs and sensitive payloads from records, logs and evidence links. Retain checksums only for synthetic fixtures. Restrict access, review artifacts before sharing and record redaction and provenance; never rely on debug logs being safe. |

## Open decisions and handoff

| Decision | Accountable package |
| --- | --- |
| Approve or revise proposed targets and applicability before release. | FND-02 |
| Final multisite topology and clock-error measurement, including evidence available after isolation. | LAB-02 |
| Operational evidence retention duration beyond the claim lifetime, access control and incident hold process. | OBS-03 |
| Client-specific socket detection, reconnect and supported versions. | NET-01 |
| Whether optional historical viewing can be enabled and its permitted age. | ISO-01 |

OBS-02 consumes this map and the signals from the owning workstreams. It must compare intended and applied revisions and normalized non-secret global policy separately from local differences, and demonstrate actionable, payload-free signals for key mismatch, missed notification, stalled job and missing object. This document does not specify a pipeline, dashboard or diagnostics endpoint.

## Acceptance traceability

| OBS-01 acceptance clause | Evidence |
| --- | --- |
| Each objective: measurement, observation point, threshold and operator action | [Measurement map](#measurement-map), with FND-02 row references and [operational signals](#operational-signals-and-actions) |
| SQL and file lag, writer authority, commit stalls, pool waits | [Operational signals](#operational-signals-and-actions); SQL/File RPO and zero escape in [measurement map](#measurement-map) |
| Config revision, notification gaps, job ownership and readiness | [Operational signals](#operational-signals-and-actions); A1–A7, N1–N5, J0–J5 and readiness in [measurement map](#measurement-map) |
| Exclude tokens, item contents and signed URLs | [Incident and drill record](#incident-and-drill-record), redaction and access |
| Release evidence and old-writer proof | [Incident and drill record](#incident-and-drill-record), ledger and fencing evidence |
