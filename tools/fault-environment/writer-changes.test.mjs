import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { ReconciliationFailure, reconcile } from "./ledger.mjs";

// Set before importing lib.mjs: Server captures its binary once. This entry point exists only in cargo's test binary.
assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL-feature unit-test executable");
const scratch = mkdtempSync(join(tmpdir(), "vw-db07-"));
const quote = (text) => `'${text.replaceAll("'", "'\\''")}'`;
const wrapper = join(scratch, "replica");
writeFileSync(wrapper, `#!/bin/sh\nexec ${quote(resolve(process.env.VW_BASELINE_TEST_BIN))} --exact db::writer::tests::writer_pool_lab_replica --ignored --nocapture\n`, { mode: 0o700 });
process.env.VW_BASELINE_BIN = wrapper;
process.once("exit", () => rmSync(scratch, { recursive: true, force: true }));
const { WriterPair } = await import("./writer-pair.mjs");
const { Lab } = await import("./lab.mjs");
const { CLIENT_VERSION, Recorder, encrypted, signUp, until } = await import("../standalone-baseline/lib.mjs");
const { expectUnavailable } = await import("../standalone-baseline/iam04-client.mjs");
const literal = (text) => `'${text.replaceAll("'", "''")}'`;
const reached = (fault) => Promise.race([fault.held, delay(3_000).then(() => { throw new Error("fault boundary was not reached"); })]);
const repetitions = Number(process.env.VW_DB07_REPETITIONS ?? 5);
assert.ok(Number.isInteger(repetitions) && repetitions > 0 && repetitions <= 5);

class Enrollment extends Recorder {
    constructor(lab, replica, ledger) {
        super(lab.server(replica));
        Object.assign(this, { lab, replica, ledger });
    }
    call(actor, method, path, options) {
        let effect;
        if (path === "/identity/accounts/register/finish") effect = { kind: "user", email: options.json.email };
        else if (path === "/identity/connect/token") effect = { kind: "device", device: options.form.deviceIdentifier };
        else assert.equal(path, "/identity/accounts/register/send-verification-email");
        return this.lab.call(this.replica, method, path, options, effect && { ledger: this.ledger, effect: { ...effect, actor } });
    }
}

for (let repetition = 1; repetition <= repetitions; repetition++) {
    for (const scenario of ["planned", "forced-demotion", "crash", "unfenced-split-brain"]) {
        test(`DB-07 ${scenario} repetition ${repetition}`, { timeout: 180_000 }, async (t) => {
            const lab = new Lab({ DATABASE_MIN_CONNS: "2", DATABASE_MAX_CONNS: "2", JOB_POLL_INTERVAL_MS: "0" },
                { postgresPair: true });
            const pair = new WriterPair(lab.db);
            let clean = false;
            let completed = false;
            t.after(async () => {
                try { await lab.close(); clean = true; }
                finally {
                    if (clean && completed && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
                    else t.diagnostic(`Evidence: ${lab.evidence}`);
                }
            });
            const interrupt = () => void lab.close().then(() => process.exit(130), () => process.exit(1));
            process.once("SIGINT", interrupt);
            process.once("SIGTERM", interrupt);
            t.after(() => { process.off("SIGINT", interrupt); process.off("SIGTERM", interrupt); });
            await lab.start();
            lab.event("db07-scope", { scenario, repetition, targets: "FND-02 PROPOSED: withdraw 10s, API restore 60s, SQL RPO 0",
                clock: "one host monotonic performance.now; UTC wall clock; cross-host offset not qualified",
                retirement: "pool idle_timeout <=5s; r2d2 reaper 30s; idle retirement <=35s; held handles are not reaped",
                workload: "diagnostic two-replica workload, not FND-02 steady load",
                build: process.env.VW_DB07_BUILD ?? process.env.GITHUB_SHA ?? "unrecorded" });

            const enrollment = lab.ledger("enrollment");
            const editor = await signUp(new Enrollment(lab, "A", enrollment), "db07-editor");
            const victim = await signUp(new Enrollment(lab, "B", enrollment), "db07-victim");
            lab.seal(enrollment);
            const ledger = lab.ledger("writes");
            const sync = (replica, token = editor.token) => lab.call(replica, "GET", "/api/sync", { token });
            const write = (replica, marker = randomUUID()) => lab.call(replica, "POST", "/api/ciphers", {
                token: editor.token, json: { type: 2, name: encrypted(marker), secureNote: { type: 0 } },
            }, { ledger, effect: { kind: "cipher", marker, actor: "editor" } });
            const probe = async (effect, _witness, port = lab.db.writerPort ?? 5432) => {
                const sql = (query) => pair.sql(port, query);
                let count;
                if (effect.kind === "cipher") count = await sql(`SELECT count(*) FROM ciphers WHERE name = ${literal(encrypted(effect.marker))}`);
                else if (effect.kind === "user") count = await sql(`SELECT count(*) FROM users WHERE email = ${literal(effect.email)}`);
                else if (effect.kind === "device") count = await sql(`SELECT count(*) FROM devices WHERE uuid = ${literal(effect.device)}`);
                else if (effect.kind === "stamp") count = await sql(`SELECT count(*) FROM users WHERE email = ${literal(effect.email)} AND security_stamp = 'db07-revoked'`);
                else if (effect.kind === "isolated-stamp") count = await sql(`SELECT count(*) FROM users WHERE email = ${literal(effect.email)} AND security_stamp = 'db07-new-writer-only'`);
                else throw new Error("unknown ledger effect");
                return count === "0" ? "absent" : count === "1" ? "present" : "partial";
            };
            assert.equal((await write("A")).status, 200);
            assert.equal((await write("B")).status, 200);

            // A role-validation query can itself stall while PostgreSQL or a proxy still acknowledges TCP packets.
            // The caller's deadline must still end the HTTP request, and recovery must release abandoned permits.
            const validation = lab.proxies.A.interrupt("hold", /transaction_read_only/, { always: true });
            const waitStart = performance.now();
            const waiting = [sync("A"), sync("A"), sync("A")];
            await reached(validation);
            try {
                const answers = await Promise.race([Promise.all(waiting), delay(3_000).then(() => { throw new Error("checkout deadline exceeded"); })]);
                for (const answer of answers) expectUnavailable(answer, "blocked checkout validation");
                assert.ok(performance.now() - waitStart < 3_000);
                lab.event("bounded-validation-wait", { durationMs: performance.now() - waitStart, configuredLimitMs: 2_000, requests: 3 });
            } finally {
                lab.proxies.A.clear();
                await Promise.allSettled(waiting);
            }
            await until("abandoned checkouts release capacity", async () => (await sync("A")).status === 200);

            // Both idle pools lose their original backend sessions without a checkout. Reopening needs no restart.
            const idlePids = await pair.sql(5432, "SELECT string_agg(pid::text, ',') FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B')");
            assert.match(idlePids, /^\d+(,\d+)*$/);
            const idleStart = performance.now();
            await until("all original idle sessions retired", async () => await pair.sql(5432,
                `SELECT count(*) FROM pg_stat_activity WHERE pid IN (${idlePids})`) === "0", 37_000);
            lab.event("idle-sessions-retired", { durationMs: performance.now() - idleStart, limitMs: 35_000, schedulingAllowanceMs: 2_000 });
            assert.equal((await sync("A")).status, 200);
            assert.equal((await sync("B")).status, 200);

            // A live server can answer SELECT 1 after becoming read-only. Retained sessions must fail checkout too.
            let activeRead;
            let heldRead;
            if (scenario === "forced-demotion") {
                heldRead = lab.proxies.A.interrupt("hold", /FROM\s+\(*"ciphers"/);
                // A longer-lived diagnostic client lets the held handle cross a complete reaper interval.
                activeRead = fetch(`${lab.server("A").url}/api/sync`, {
                    headers: { Authorization: `Bearer ${editor.token}`, "Device-Type": "9", "Bitwarden-Client-Version": CLIENT_VERSION },
                    signal: AbortSignal.timeout(45_000),
                }).then(async (response) => ({ status: response.status, body: await response.json() }));
                await reached(heldRead); // The handler already owns its DbConn; this is beyond checkout validation.
            }
            const readOnlyAt = performance.now();
            await pair.sql(5432, "ALTER SYSTEM SET default_transaction_read_only = on");
            await pair.sql(5432, "SELECT pg_reload_conf()");
            try {
                if (activeRead) {
                    await delay(35_000); // Cross the pool idle limit plus a complete reaper interval without returning the handle.
                    heldRead.release();
                    assert.equal((await activeRead).status, 200, "read-only does not fence a read already past checkout");
                    lab.proxies.A.clear();
                    lab.event("held-read-without-fence", { finding: true, status: 200,
                        durationMs: performance.now() - readOnlyAt, bound: "unbounded if the active request keeps reading" });
                }
                for (const replica of ["A", "B"]) expectUnavailable(await sync(replica), "live read-only former writer");
                assert.equal(await pair.sql(5432, "SELECT 1"), "1", "a ping would still succeed");
                expectUnavailable(await write("A"), "live read-only server refuses writes");
                lab.event("live-read-only-refused", { replicas: 2, observerPingSucceeded: true });
            } finally {
                await pair.sql(5432, "ALTER SYSTEM SET default_transaction_read_only = off");
                await pair.sql(5432, "SELECT pg_reload_conf()");
            }
            assert.equal((await sync("A")).status, 200);

            // Commit acknowledgement means WAL is durable at both members. No acknowledged revocation may be lost.
            await pair.seed();
            if (scenario === "planned") {
                const url = new URL(lab.db.url("contract"));
                url.searchParams.set("sslmode", "disable");
                const standbyUrl = new URL(url.href);
                // Both URLs still use loopback; the second bypasses the writer endpoint for a deliberate standby probe.
                const standbyAddress = await lab.db.runtime.addressFor(5433);
                standbyUrl.port = standbyAddress.split(":")[1];
                for (const name of ["writer_session_contract", "writer_migration_contract", "writer_commit_result"]) {
                    const { stdout } = await promisify(execFile)(resolve(process.env.VW_BASELINE_TEST_BIN),
                        ["--exact", `db::writer::tests::${name}`, "--ignored", "--nocapture"],
                        { timeout: 30_000, env: { ...process.env, VW_DB07_DATABASE_URL: url.href,
                            VW_DB07_STANDBY_URL: standbyUrl.href, ENV_FILE: "/dev/null",
                            DATABASE_TIMEOUT: "2", DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "2" } });
                    assert.match(stdout, /1 passed; 0 failed/);
                    lab.event("writer-session-contract", { contract: name, results: stdout.split("\n").filter((line) => line.startsWith("DB07 ")) });
                }
            }
            if (scenario === "planned") {
                // Preflight succeeded; change the server while the lock request is held on the wire.
                const guard = lab.proxies.A.interrupt("hold", /pg_try_advisory_xact_lock/);
                const attempt = promisify(execFile)(resolve(process.env.VW_BASELINE_TEST_BIN),
                    ["--exact", "db::writer::tests::writer_migrate_once", "--ignored", "--nocapture"],
                    { timeout: 15000, env: { ...process.env, VW_DB07_DATABASE_URL: lab.proxies.A.url, ENV_FILE: "/dev/null" } });
                try {
                    await reached(guard);
                    await pair.sql(5432, "ALTER SYSTEM SET default_transaction_read_only = on");
                    await pair.sql(5432, "SELECT pg_reload_conf()");
                    guard.release();
                    assert.match((await attempt).stdout, /migration-result=Err\(NotWriter/);
                    lab.event("migration-post-lock-role-change", { outcome: "NotWriter", stepRan: false });
                } finally {
                    lab.proxies.A.clear();
                    await pair.sql(5432, "ALTER SYSTEM SET default_transaction_read_only = off");
                    await pair.sql(5432, "SELECT pg_reload_conf()");
                    await attempt.catch(() => {});
                }
            }
            const revoke = await lab.control(ledger, "A", { kind: "stamp", email: victim.account.email, actor: "operator" }, async () => {
                await pair.sql(5432, `UPDATE users SET security_stamp = 'db07-revoked' WHERE email = ${literal(victim.account.email)}`);
                return { status: 200 };
            });
            // Direct control is ledgered separately from Lab.call's HTTP offers.
            assert.equal(revoke.status, 200);
            assert.equal((await sync("A", victim.token)).status, 401);
            assert.equal(await probe({ kind: "stamp", email: victim.account.email }, {}, 5433), "present");

            // A connection can also die in the mutation body, before COMMIT is sent at all.
            const bodyFault = lab.proxies.A.interrupt("cut", /^INSERT INTO "ciphers"/);
            const bodyMarker = randomUUID();
            let bodyResult;
            const bodyTrips = await lab.proxies.A.record(async () => { bodyResult = await write("A", bodyMarker); });
            assert.ok(bodyFault.fired);
            expectUnavailable(bodyResult, "connection lost inside transaction body");
            lab.proxies.A.clear();
            assert.equal(bodyTrips.filter(({ kind, sql }) => kind === "execute" && /^INSERT INTO "ciphers"/.test(sql)).length, 1);
            assert.equal(bodyTrips.filter(({ kind, sql }) => kind === "execute" && sql === "COMMIT").length, 0);
            for (const port of [5432, 5433]) assert.equal(await probe({ kind: "cipher", marker: bodyMarker }, {}, port), "absent");
            lab.event("interrupted-transaction-body", { status: bodyResult.status, mutationAttempts: 1, commits: 0 });

            // Missing COMMIT reply: cut before and after COMMIT, then check state. Never retry the mutation.
            for (const mode of ["cut", "cut-after"]) {
                const fault = lab.proxies.A.interrupt(mode, /^COMMIT$/);
                const marker = randomUUID();
                let result;
                const trips = await lab.proxies.A.record(async () => { result = await write("A", marker); });
                assert.ok(fault.fired, "commit boundary reached");
                expectUnavailable(result, `commit ${mode}`);
                assert.equal(trips.filter(({ kind, sql }) => kind === "execute" && /^INSERT INTO "ciphers"/.test(sql)).length, 1,
                    "the mutation was dispatched once");
                assert.equal(trips.filter(({ kind, sql }) => kind === "execute" && sql === "COMMIT").length, 1,
                    "COMMIT was dispatched once");
                lab.proxies.A.clear();
                const expected = mode === "cut" ? "absent" : "present";
                assert.equal(await probe({ kind: "cipher", marker }, {}), expected);
                assert.equal(await probe({ kind: "cipher", marker }, {}, 5433), expected);
                lab.event("ambiguous-commit-checked", { mode, expected, status: result.status, mutationAttempts: 1 });
            }

            if (scenario === "unfenced-split-brain") {
                // Keep an authenticated request alive on the old writer while only the replication link is removed.
                await pair.isolateReplication();
                const held = lab.proxies.A.interrupt("hold", /FROM "users"/);
                const pendingRead = sync("A");
                await reached(held);
                await pair.promote();
                // A new revocation exists only at the new writer. The old primary remains writable and reachable.
                const unsafeVictim = editor.account.email;
                const isolated = lab.ledger("isolated-revocation");
                await lab.control(isolated, "new-writer", { kind: "isolated-stamp", email: unsafeVictim, actor: "operator" }, async () => {
                    await pair.sql(5433, `UPDATE users SET security_stamp = 'db07-new-writer-only' WHERE email = ${literal(unsafeVictim)}`);
                    return { status: 200 };
                });
                lab.seal(isolated);
                lab.event("isolated-new-revocation", await reconcile(isolated.path, (effect, witness) => probe(effect, witness, 5433)));
                lab.event("isolated-old-revocation-missing", { state: await probe({ kind: "isolated-stamp", email: unsafeVictim }, {}, 5432) });
                const start = performance.now();
                held.release();
                assert.equal((await pendingRead).status, 200, "unfenced held authorization read demonstrates stale success");
                lab.proxies.A.clear();
                // Keep old sessions active below the idle timeout: there is no finite authority-loss bound here.
                const staleMarker = randomUUID();
                assert.equal((await write("A", staleMarker)).status, 200, "role check cannot distinguish an unfenced primary");
                assert.equal(await probe({ kind: "cipher", marker: staleMarker }, {}, 5432), "present");
                assert.equal(await probe({ kind: "cipher", marker: staleMarker }, {}, 5433), "absent");
                for (let i = 0; i < 6; i++) {
                    for (const answer of await Promise.all([sync("A"), sync("A")])) assert.equal(answer.status, 200);
                    await delay(1_000);
                }
                lab.event("fencing-precondition-violated", { finding: true, staleReadObservedMs: performance.now() - start,
                    staleReadResponses: 13, worstCaseWindowMs: null, worstCase: "unbounded while old sessions stay active", staleWriteAccepted: true });
                await pair.stopPrimary();
                await pair.returnAsStalePrimary();
                const returnedMarker = randomUUID();
                assert.equal((await write("A", returnedMarker)).status, 200, "a returning unfenced writer is still not distinguishable by role");
                assert.equal(await probe({ kind: "cipher", marker: returnedMarker }, {}, 5432), "present");
                assert.equal(await probe({ kind: "cipher", marker: returnedMarker }, {}, 5433), "absent");
                lab.event("returning-stale-writer-accepted", { finding: true, status: 200, presentOnOld: true, absentOnNew: true });
                // Capture both histories before any destructive recovery. The new writer comparison must FAIL.
                lab.seal(ledger);
                await assert.rejects(() => reconcile(ledger.path, (effect, witness) => probe(effect, witness, 5433)),
                    (error) => {
                        assert.ok(error instanceof ReconciliationFailure);
                        assert.ok(error.report.results.some(({ classification }) => classification === "acknowledged-and-LOST"));
                        lab.event("unsafe-new-history", error.report);
                        return true;
                    });
                lab.event("unsafe-old-history", await reconcile(ledger.path, (effect, witness) => probe(effect, witness, 5432)));
                await pair.stopPrimary();
                completed = true;
                return;
            }

            let pending;
            let pendingRead;
            if (scenario === "forced-demotion") {
                const held = lab.proxies.A.interrupt("hold", /^COMMIT$/);
                pending = write("A");
                await reached(held); // This transaction has written its rows and revision but has not committed.
            } else {
                const held = lab.proxies.A.interrupt("hold", /FROM "users"/);
                pendingRead = sync("A");
                await reached(held);
            }
            let migrationWait;
            let lockHolder;
            const migrationAttempt = async () => {
                const url = new URL(lab.db.url("db07-migration-wait"));
                url.searchParams.set("sslmode", "disable");
                return promisify(execFile)(resolve(process.env.VW_BASELINE_TEST_BIN),
                    ["--exact", "db::writer::tests::writer_migrate_once", "--ignored", "--nocapture"],
                    { timeout: 15000, env: { ...process.env, VW_DB07_DATABASE_URL: url.href, ENV_FILE: "/dev/null" } });
            };
            if (scenario === "planned") {
                lockHolder = pair.db.sql("BEGIN; SELECT pg_advisory_xact_lock(8536411918178607476); SELECT pg_sleep(60)",
                    { application: "db07-migration-lock", timeout: 65000 }).catch(() => {});
                await until("migration lock held", async () => await pair.sql(5432,
                    "SELECT count(*) FROM pg_stat_activity WHERE application_name='db07-migration-lock' AND wait_event='PgSleep'") === "1");
                migrationWait = migrationAttempt();
                await delay(1200);
                assert.equal(await pair.sql(5432, "SELECT count(*) FROM pg_stat_activity WHERE application_name='vw-db07-migration-wait'"), "1");
            }
            const faultAt = performance.now();
            lab.event("writer-fault-start", { scenario });
            await pair.stopPrimary(scenario === "crash");
            if (migrationWait) {
                assert.match((await migrationWait).stdout, /migration-result=Err\(Unavailable/);
                await lockHolder;
            }
            lab.proxies.A.clear();
            if (pending) expectUnavailable(await pending, "old writer demoted mid-transaction");
            if (pendingRead) {
                expectUnavailable(await pendingRead, "held authorization read on fenced writer");
                lab.event("held-authorization-fenced", { durationMs: performance.now() - faultAt, staleSuccesses: 0 });
            }
            const outageAt = performance.now();
            const outage = await Promise.all([sync("A"), sync("B")]);
            for (const answer of outage) expectUnavailable(answer, "no writer");
            assert.ok(performance.now() - outageAt < 3_000, "DATABASE_TIMEOUT=2 bounds queue plus validation");
            lab.event("writer-withdrawn", { durationMs: performance.now() - faultAt, targetMs: 10_000 });
            assert.ok(performance.now() - faultAt < 10_000);
            const promotionAt = performance.now();
            await pair.promote();
            if (migrationWait) {
                assert.match((await migrationAttempt()).stdout, /migration-result=Ok/);
                lab.event("migration-promotion-while-waiting", { old: "Unavailable", promoted: "Ok", terminalFailure: false });
            }
            assert.equal((await write("B")).status, 200);
            lab.event("first-write-after-promotion", { durationMs: performance.now() - promotionAt,
                fromFaultMs: performance.now() - faultAt, targetMs: 60_000 });
            assert.ok(performance.now() - faultAt < 60_000);
            for (const replica of ["A", "B"]) assert.equal((await sync(replica, victim.token)).status, 401,
                "first authorization on new writer enforces pre-switch revocation");

            // Return the old writer as a real hot standby, then deliberately misroute all new sessions to it.
            await pair.returnAsStandby();
            await lab.db.routeWriter(5432);
            await pair.sql(5433, "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B')");
            const standbyAt = performance.now();
            for (const replica of ["A", "B"]) expectUnavailable(await sync(replica), "standby refuses authoritative sync");
            const refused = await write("A");
            expectUnavailable(refused, "standby refuses mutation");
            lab.event("old-standby-refused", { durationMs: performance.now() - standbyAt, staleAuthoritativeSuccesses: 0 });
            await lab.db.routeWriter(5433);

            // OBS-01 restore definition: 30 seconds, one real write/read probe per second, all must succeed here.
            const restoreAt = performance.now();
            for (let i = 0; i < 30; i++) {
                const replica = i % 2 ? "B" : "A";
                const answer = await write(replica);
                assert.equal(answer.status, 200);
                const state = await sync(replica);
                assert.equal(state.status, 200);
                assert.ok(state.body.ciphers.some(({ id }) => id === answer.body.id));
                await delay(Math.max(0, restoreAt + (i + 1) * 1_000 - performance.now()));
            }
            lab.event("api-restore-window", { durationMs: performance.now() - restoreAt, probes: 30,
                successes: 30, startAfterFaultMs: restoreAt - faultAt, targetMs: 60_000 });
            assert.ok(restoreAt - faultAt < 60_000);
            // Reconcile every offered mutation from disk, including ambiguous operations and the revocation control.
            lab.seal(ledger);
            lab.event("reconciled-writes", await reconcile(ledger.path, probe));
            lab.event("reconciled-enrollment", await reconcile(enrollment.path, probe));
            lab.event("reconciled-returned-standby", await reconcile(ledger.path, (effect, witness) => probe(effect, witness, 5432)));
            completed = true;
        });
    }
}
