// Direct pool contracts: no later model read may conceal a checkout/COMMIT failure.
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
const scratch = mkdtempSync(join(tmpdir(), "vw-db07-checkout-"));
const wrapper = join(scratch, "replica");
writeFileSync(wrapper, `#!/bin/sh\nexec '${bin.replaceAll("'", "'\\''")}' --exact db::writer::tests::writer_pool_lab_replica --ignored --nocapture\n`, { mode: 0o700 });
process.env.VW_BASELINE_BIN = wrapper;
process.once("exit", () => rmSync(scratch, { recursive: true, force: true }));
const { Lab } = await import("./lab.mjs");
const { PostgresProxy } = await import("../standalone-baseline/pg-proxy.mjs");
const { until } = await import("../standalone-baseline/lib.mjs");
const exec = promisify(execFile);

function driver(url, standalone = false, size = 2, minimum = size) {
    const child = spawn(bin, ["--exact", "db::writer::tests::writer_checkout_driver", "--ignored", "--nocapture"], {
        env: { ...process.env, VW_DB07_DATABASE_URL: url, DATABASE_URL: url, ENV_FILE: "/dev/null", DATABASE_TIMEOUT: "30",
            DATABASE_MIN_CONNS: String(minimum), DATABASE_MAX_CONNS: String(size), ...(standalone && { VW_DB07_LAB_STANDALONE: "1" }) },
        stdio: ["pipe", "pipe", "pipe"],
    });
    const rows = [];
    child.stderr.resume(); // Never echo connection diagnostics.
    createInterface({ input: child.stdout }).on("line", (line) => { if (line.startsWith("DB07 {")) rows.push(JSON.parse(line.slice(5))); });
    const done = new Promise((resolve) => child.once("exit", (code) => resolve(code)));
    return { pid: child.pid, rows, send: (line) => child.stdin.write(`${line}\n`),
        next: (predicate, ms = 7000) => until("checkout driver event", () => rows.find(predicate), ms),
        async close() {
            child.stdin.end("quit\n");
            const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
            try { assert.equal(await done, 0); } finally { clearTimeout(timer); }
        } };
}

async function fixture(t, pair = false) {
    const lab = new Lab({ JOB_POLL_INTERVAL_MS: "0" }, { postgresPair: pair });
    await lab.start();
    t.after(() => lab.close());
    const url = new URL(lab.db.url("db07-checkout"));
    url.searchParams.set("sslmode", "disable");
    return { lab, url };
}

test("DB-07 shared deadline, ceiling, cancellation permits and inner wait", { timeout: 45000 }, async (t) => {
    const { lab, url } = await fixture(t);
    const proxy = await PostgresProxy.start(url.href);
    const d = driver(proxy.url);
    t.after(async () => { proxy.clear(); await d.close(); await proxy.stop(); });
    await d.next((x) => x.event === "ready");
    // A TCP-ACKing proxy holds validation: timeout must not free permits and multiply stuck workers.
    proxy.interrupt("hold", /transaction_read_only/, { always: true });
    d.send("get ceiling1"); d.send("get ceiling2");
    for (const id of ["ceiling1", "ceiling2"]) {
        const r = await d.next((x) => x.id === id);
        assert.equal(r.status, 503); assert.ok(r.ms >= 4900 && r.ms < 5600, JSON.stringify(r));
    }
    d.send("state");
    assert.equal((await d.next((x) => x.event === "state")).permits, 0);
    proxy.clear();
    await delay(200);
    d.send("hold held1"); d.send("hold held2");
    await d.next((x) => x.id === "held1"); await d.next((x) => x.id === "held2");
    proxy.interrupt("hold", /transaction_read_only/, { always: true });
    d.send("get shared");
    await delay(3000); d.send("release");
    const shared = await d.next((x) => x.id === "shared");
    assert.equal(shared.status, 503); assert.ok(shared.ms >= 4900 && shared.ms < 5600, JSON.stringify(shared));
    proxy.clear(); d.send("release"); await delay(200);
    // Occupy r2d2 directly, leaving the semaphore free. An unbounded inner wait leaks its permit after caller timeout.
    d.send("rawhold"); await d.next((x) => x.event === "rawheld");
    d.send("permithold"); await d.next((x) => x.event === "permitsheld");
    d.send("get inner"); await delay(3000); d.send("permitrelease");
    assert.equal((await d.next((x) => x.id === "inner")).status, 503);
    await delay(250); d.rows.splice(0); d.send("state");
    assert.equal((await d.next((x) => x.event === "state")).permits, 1);
    d.send("permitrelease");
    d.send("rawrelease");
    lab.event("checkout-contract", { ceilingMs: 5000, sharedQueueMs: shared.ms, abandonedPermits: 0, innerWaitBounded: true });
});

// Real Linux socket failure: dropping the existing libpq->endpoint tuple suppresses ACK/FIN/RST. New tuples still work.
test("DB-07 Linux silent peer releases the full pool", { skip: process.platform !== "linux", timeout: 60000 }, async (t) => {
    const { lab, url } = await fixture(t, true);
    const { WriterPair } = await import("./writer-pair.mjs");
    const pair = new WriterPair(lab.db);
    await pair.seed();
    const d = driver(url.href, false, 10);
    const rules = [];
    t.after(async () => {
        for (const args of rules.reverse()) await exec("sudo", ["-n", "iptables", "-D", "OUTPUT", ...args]);
        await d.close();
    });
    await d.next((x) => x.event === "ready");
    d.send("query");
    await until("query is in flight before packet loss", async () => await pair.sql(5432,
        "SELECT count(*) FROM pg_stat_activity WHERE application_name='vw-db07-checkout' AND wait_event='PgSleep'") === "1");
    const { stdout } = await exec("ss", ["-tnp", "state", "established"]);
    const ports = stdout.split("\n").filter((line) => line.includes(`pid=${d.pid},`) && line.includes(`127.0.0.1:${url.port}`))
        .map((line) => line.trim().split(/\s+/)[2].split(":").at(-1));
    assert.equal(ports.length, 10, "all ten original libpq sockets must be identified");
    const start = performance.now();
    for (const port of ports) {
        assert.match(port, /^\d+$/);
        const args = ["-p", "tcp", "-s", "127.0.0.1", "--sport", port, "--dport", url.port, "-j", "DROP"];
        await exec("sudo", ["-n", "iptables", "-I", "OUTPUT", ...args]); rules.push(args);
        const reverse = ["-p", "tcp", "-s", "127.0.0.1", "--sport", url.port, "--dport", port, "-j", "DROP"];
        await exec("sudo", ["-n", "iptables", "-I", "OUTPUT", ...reverse]); rules.push(reverse);
    }
    await pair.stopPrimary();
    await pair.promote();
    // Fence/stop and promotion cannot deliver FIN/RST across the dropped tuples. New tuples use the promoted writer.
    for (let i = 0; i < 10; i++) d.send(`get silent${i}`);
    for (let i = 0; i < 10; i++) await d.next((x) => x.id === `silent${i}`);
    let first;
    for (let i = 0; i < 15; i++) {
        d.send(`hold recovered${i}`);
        const r = await d.next((x) => x.id === `recovered${i}`);
        if (r.status === 200) { first = performance.now() - start; break; }
    }
    assert.ok(first && first < 12000, `first success ${first}`);
    for (let i = 0; i < 9; i++) {
        d.send(`hold full${i}`); assert.equal((await d.next((x) => x.id === `full${i}`)).status, 200);
    }
    const fullCapacityMs = performance.now() - start;
    const lostQuery = await d.next((x) => x.event === "query-lost");
    assert.ok(lostQuery.ms < 12000);
    d.send("state"); assert.equal((await d.next((x) => x.event === "state")).permits, 0);
    lab.event("silent-peer-recovered", { firstSuccessMs: first, fullCapacityMs, fullPool: 10, inFlightLostMs: lostQuery.ms, tcpUserTimeoutMs: 5000, noReset: true });
});

test("DB-07 idle cap retires deployment only, including a 20-second regression", { timeout: 115000 }, async (t) => {
    const { lab, url } = await fixture(t);
    for (const standalone of [false, true]) {
        const name = `db07-idle-${standalone}`;
        url.searchParams.set("application_name", name);
        const d = driver(url.href, standalone);
        try {
            await d.next((x) => x.event === "ready");
            // Return both handles eight seconds before the first 30s reaper pass: 5s must expire then, 20s must miss it.
            await delay(22000);
            d.send("hold idle1"); d.send("hold idle2");
            await d.next((x) => x.id === "idle1"); await d.next((x) => x.id === "idle2");
            const pids = await lab.db.sql(`SELECT string_agg(pid::text, ',') FROM pg_stat_activity WHERE application_name='${name}'`);
            assert.match(pids, /^\d+,\d+$/);
            d.send("release"); d.send("release");
            if (standalone) {
                await delay(35000);
                assert.equal(await lab.db.sql(`SELECT count(*) FROM pg_stat_activity WHERE pid IN (${pids})`), "2");
            } else {
                await until("five-second idle cap, not twenty", async () => await lab.db.sql(
                    `SELECT count(*) FROM pg_stat_activity WHERE pid IN (${pids})`) === "0", 35500);
            }
        } finally { await d.close(); }
    }
});

test("DB-07 COMMIT result itself is an outage", { timeout: 20000 }, async (t) => {
    const { lab, url } = await fixture(t);
    const { stdout } = await exec(bin, ["--exact", "db::writer::tests::writer_commit_result", "--ignored", "--nocapture"],
        { timeout: 12000, env: { ...process.env, VW_DB07_DATABASE_URL: url.href, DATABASE_URL: url.href, ENV_FILE: "/dev/null", DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "2" } });
    assert.match(stdout, /1 passed; 0 failed/);
    lab.event("commit-result-contract", { outcome: "503", laterRead: false });
});


test("DB-07 migration rechecks writer after acquiring lock", { timeout: 20000 }, async (t) => {
    const { lab, url } = await fixture(t);
    const proxy = await PostgresProxy.start(url.href);
    const guard = proxy.interrupt("hold", /pg_try_advisory_xact_lock/);
    const attempt = exec(bin, ["--exact", "db::writer::tests::writer_migrate_once", "--ignored", "--nocapture"],
        { timeout: 12000, env: { ...process.env, VW_DB07_DATABASE_URL: proxy.url, ENV_FILE: "/dev/null" } });
    try {
        await Promise.race([guard.held, delay(3000).then(() => { throw new Error("migration lock boundary not reached"); })]);
        await lab.db.sql("ALTER SYSTEM SET default_transaction_read_only = on");
        await lab.db.sql("SELECT pg_reload_conf()");
        guard.release();
        assert.match((await attempt).stdout, /migration-result=Err\(NotWriter/);
        lab.event("migration-post-lock-role-change", { outcome: "NotWriter", stepRan: false });
    } finally {
        proxy.clear();
        await lab.db.sql("ALTER SYSTEM SET default_transaction_read_only = off");
        await lab.db.sql("SELECT pg_reload_conf()");
        await attempt.catch(() => {});
        await proxy.stop();
    }
});


test("DB-07 standalone PostgreSQL preserves legacy builder settings", { timeout: 20000 }, async (t) => {
    const { lab, url } = await fixture(t);
    const d = driver(url.href, true, 10, 2);
    try {
        await d.next((x) => x.event === "ready");
        d.send("settings");
        assert.deepEqual(await d.next((x) => x.event === "settings"),
            { event: "settings", max: 10, min: 2, idle: 600, lifetime: 1800, timeout: 30 });
        lab.event("standalone-builder", { max: 10, min: 2, idle: 600, lifetime: 1800, timeout: 30 });
    } finally { await d.close(); }
});
