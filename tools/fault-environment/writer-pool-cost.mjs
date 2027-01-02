// Diagnostic TLS/churn comparison using the same server executable and default pool size in both modes.
// Usage: VW_BASELINE_TEST_BIN=<postgresql test binary> node writer-pool-cost.mjs <standalone|deployment> <result.json>
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { reconcile } from "./ledger.mjs";

const [mode, output] = process.argv.slice(2);
assert.ok(["standalone", "deployment"].includes(mode) && output);
const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
const scratch = mkdtempSync(join(tmpdir(), "vw-db07-cost-"));
const quote = (text) => `'${text.replaceAll("'", "'\\''")}'`;
const wrapper = join(scratch, "replica");
writeFileSync(wrapper, `#!/bin/sh\nexec ${quote(bin)} --exact db::writer::tests::writer_pool_lab_replica --ignored --nocapture\n`, { mode: 0o700 });
process.env.VW_BASELINE_BIN = wrapper;
const { Lab } = await import("./lab.mjs");
const { Recorder, signUp, until } = await import("../standalone-baseline/lib.mjs");
const exec = promisify(execFile);
const lab = new Lab({ DATABASE_MIN_CONNS: "2", DATABASE_MAX_CONNS: "10", DATABASE_TIMEOUT: "30", JOB_POLL_INTERVAL_MS: "0",
    ...(mode === "standalone" && { VW_DB07_LAB_STANDALONE: "1" }) });
const literal = (value) => `'${value.replaceAll("'", "''")}'`;
const stats = (samples) => {
    const durations = samples.map(({ ms }) => ms).sort((a, b) => a - b);
    return { samples: samples.length, p50Ms: durations[Math.ceil(durations.length * .5) - 1],
        p99Ms: durations[Math.ceil(durations.length * .99) - 1], maxMs: durations.at(-1),
        statuses: samples.reduce((counts, { status }) => ({ ...counts, [status]: (counts[status] ?? 0) + 1 }), {}) };
};
let complete = false;
const interrupt = () => void lab.close().finally(() => { rmSync(scratch, { recursive: true, force: true }); process.exit(130); });
process.once("SIGINT", interrupt);
process.once("SIGTERM", interrupt);
try {
    await lab.start();
    // Test-only CA/leaf. Private keys stay in owned files and are copied over stdin, never command arguments or logs.
    const ca = join(lab.dir, "ca.crt");
    const caKey = join(lab.dir, "ca.key");
    const cert = join(lab.dir, "server.crt");
    const key = join(lab.dir, "server.key");
    const csr = join(lab.dir, "server.csr");
    const openssl = (args) => exec("openssl", args, { timeout: 15_000 });
    await openssl(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=DB07 diagnostic CA",
        "-keyout", caKey, "-out", ca]);
    await openssl(["req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-addext", "subjectAltName=IP:127.0.0.1,DNS:localhost", "-keyout", key, "-out", csr]);
    await openssl(["x509", "-req", "-in", csr, "-CA", ca, "-CAkey", caKey, "-CAcreateserial", "-days", "1",
        "-copy_extensions", "copy", "-out", cert]);
    const prefix = await lab.db.runtime.sqlClient();
    for (const [source, destination] of [[cert, "/tmp/db07-server.crt"], [key, "/tmp/db07-server.key"]]) {
        execFileSync(prefix[0], [...prefix.slice(1), "sh", "-c",
            `umask 077; cat > ${destination}; chown postgres:postgres ${destination}`], { input: readFileSync(source), timeout: 10_000 });
    }
    for (const query of ["ALTER SYSTEM SET ssl_cert_file = '/tmp/db07-server.crt'",
        "ALTER SYSTEM SET ssl_key_file = '/tmp/db07-server.key'", "ALTER SYSTEM SET ssl = on", "SELECT pg_reload_conf()"]) await lab.db.sql(query);
    await until("PostgreSQL enables TLS", async () => await lab.db.sql("SHOW ssl") === "on");
    const urls = {};
    for (const replica of ["A", "B"]) {
        const url = new URL(lab.db.url(replica));
        url.searchParams.set("sslmode", "verify-full");
        url.searchParams.set("sslrootcert", ca);
        urls[replica] = url.href;
        await lab.replicaFault(replica, "restart", { DATABASE_URL: url.href });
    }
    const { stdout } = await exec(bin, ["--exact", "db::writer::tests::writer_tls_connection_cost", "--ignored", "--nocapture"],
        { timeout: 120_000, env: { ...process.env, VW_DB07_DATABASE_URL: urls.A, ENV_FILE: "/dev/null" } });
    assert.match(stdout, /1 passed; 0 failed/);
    const connect = stdout.split("\n").find((line) => line.startsWith("DB07 tls-connect"));
    assert.ok(connect);

    const ledger = lab.ledger("setup");
    class Enrollment extends Recorder {
        call(actor, method, path, options) {
            const effect = path.endsWith("/finish") ? { kind: "user", email: options.json.email }
                : path === "/identity/connect/token" ? { kind: "device", device: options.form.deviceIdentifier } : undefined;
            if (!effect) assert.equal(path, "/identity/accounts/register/send-verification-email");
            return lab.call("A", method, path, options, effect && { ledger, effect: { ...effect, actor } });
        }
    }
    const device = await signUp(new Enrollment(lab.server("A")), "db07-cost");
    lab.seal(ledger);
    const sample = async (replica) => {
        const start = performance.now();
        try {
            const answer = await lab.call(replica, "GET", "/api/sync", { token: device.token });
            return { ms: performance.now() - start, status: answer.status };
        } catch { return { ms: performance.now() - start, status: 0 }; }
    };
    const sessions = async () => JSON.parse(await lab.db.sql("SELECT coalesce(json_agg(a.pid), '[]') FROM pg_stat_activity a " +
        "JOIN pg_stat_ssl s USING (pid) WHERE a.application_name IN ('vw-A','vw-B') AND s.ssl"));
    async function fill() {
        const blocker = lab.db.sql("BEGIN; LOCK TABLE users IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(60)",
            { application: "db07-cost-lock", timeout: 70_000 }).catch(() => {});
        let pending;
        try {
            await until("cost barrier holds users", async () => await lab.db.sql(
                "SELECT count(*) FROM pg_stat_activity WHERE application_name='db07-cost-lock' AND wait_event='PgSleep'") === "1");
            pending = Array.from({ length: 60 }, (_, i) => sample(i % 2 ? "B" : "A"));
            await until("both default-size TLS pools are full", async () => (await sessions()).length === 20, 10_000);
        } finally {
            await lab.db.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name='db07-cost-lock'");
            await blocker;
        }
        const answers = await Promise.all(pending);
        assert.ok(answers.every(({ status }) => status === 200));
        return sessions();
    }
    const initial = new Set(await fill());
    lab.event("pool-cost-steady-start", { mode, tlsSessions: initial.size, requestsPerSecond: 20, durationSeconds: 120 });
    const seen = new Set(initial);
    const observations = [{ seconds: 0, sessions: initial.size, newConnections: 0 }];
    const samples = [];
    const pending = new Set();
    const start = performance.now();
    let nextObservation = 5_000;
    for (let i = 0; i < 2400; i++) {
        await delay(Math.max(0, start + i * 50 - performance.now())); // 20 requests/s total, alternating replicas, 120 s.
        const task = sample(i % 2 ? "B" : "A").then((result) => samples.push(result));
        pending.add(task);
        void task.finally(() => pending.delete(task));
        if (performance.now() - start >= nextObservation) {
            const current = await sessions();
            for (const pid of current) seen.add(pid);
            observations.push({ seconds: (performance.now() - start) / 1000, sessions: current.length,
                newConnections: [...seen].filter((pid) => !initial.has(pid)).length });
            lab.event("pool-cost-progress", observations.at(-1));
            nextObservation += 5_000;
        }
    }
    await Promise.all(pending);
    const current = await sessions();
    for (const pid of current) seen.add(pid);
    const steady = stats(samples);
    assert.equal(steady.statuses[200], 2400);
    lab.event("pool-cost-steady-complete", steady);
    const generation = await fill();
    const idleStart = performance.now();
    let remaining;
    if (mode === "deployment") {
        await until("whole unused TLS generation retired", async () => {
            remaining = (await sessions()).filter((pid) => generation.includes(pid));
            return remaining.length === 0;
        }, 37_000);
    } else {
        await delay(35_000);
        remaining = (await sessions()).filter((pid) => generation.includes(pid));
    }
    const observedIdleMs = performance.now() - idleStart;
    if (mode === "deployment") assert.equal(remaining.length, 0, "idle timeout retires the whole unused generation, including min_idle");
    else assert.equal(remaining.length, 20, "standalone does not get the five-second idle limit");
    const coldWave = stats(await Promise.all(Array.from({ length: 40 }, (_, i) => sample(i % 2 ? "B" : "A"))));
    assert.equal(coldWave.statuses[200], 40, "healthy acquisition recovers after generation retirement");
    lab.event("pool-cost-cold-wave", { mode, observedIdleMs, retained: remaining.length, ...coldWave });
    const setup = await reconcile(ledger.path, async (effect) => {
        const query = effect.kind === "user" ? `SELECT count(*) FROM users WHERE email=${literal(effect.email)}`
            : `SELECT count(*) FROM devices WHERE uuid=${literal(effect.device)}`;
        const count = await lab.db.sql(query);
        return count === "1" ? "present" : count === "0" ? "absent" : "partial";
    });
    writeFileSync(resolve(output), JSON.stringify({ mode, diagnostic: true, profile: { max: 10, min: 2, replicas: 2,
        requestsPerSecond: 20, steadySeconds: 120, dataset: "one synthetic personal account, empty vault", tls: "verify-full; private test CA; loopback virtual endpoint" },
        connect, steady, newConnectionsDuringSteady: [...seen].filter((pid) => !initial.has(pid)).length,
        observations, wholeGeneration: { initial: 20, retainedAfterIdle: remaining.length,
            observedIdleMs, requestWave: coldWave }, setup }, null, 2) + "\n");
    complete = true;
} finally {
    await lab.close();
    process.off("SIGINT", interrupt);
    process.off("SIGTERM", interrupt);
    rmSync(scratch, { recursive: true, force: true });
    if (complete && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    else console.error(`Cost evidence: ${lab.evidence}`);
}
