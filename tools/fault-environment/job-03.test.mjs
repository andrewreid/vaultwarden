import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { promisify } from "node:util";

const exec = promisify(execFile);
const module = "jobs::postgresql::tests::";
const shellArg = (value) => "'" + value.replaceAll("'", "'\\''") + "'";

test("JOB-03 PostgreSQL claims on two replicas", { timeout: 150_000 }, async (t) => {
    assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL vaultwarden test binary");
    const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
    const scratch = mkdtempSync(join(tmpdir(), "vw-job03-"));
    const wrapper = join(scratch, "vaultwarden");
    const controls = join(scratch, "controls");
    mkdirSync(controls);
    writeFileSync(wrapper, "#!/bin/sh\nexec " + shellArg(bin) + " --exact " + module +
        "job03_lab_replica --ignored --nocapture\n", { mode: 0o700 });
    process.env.VW_BASELINE_BIN = wrapper;
    const { Lab } = await import("./lab.mjs");
    const { until } = await import("../standalone-baseline/lib.mjs");
    const { PostgresProxy } = await import("../standalone-baseline/pg-proxy.mjs");
    const lab = new Lab({ VW_JOB03_CONTROLS: controls, JOB_POLL_INTERVAL_MS: "0" });
    let closing;
    const close = () => closing ??= lab.close();
    const interrupt = (code) => void close().then(() => process.exit(code), () => process.exit(1));
    const sigint = () => interrupt(130);
    const sigterm = () => interrupt(143);
    process.on("SIGINT", sigint);
    process.on("SIGTERM", sigterm);
    process.once("exit", (code) => {
        rmSync(scratch, { recursive: true, force: true });
        if (!code && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        else process.stderr.write("JOB-03 evidence at " + lab.evidence + "\n");
    });
    t.after(async () => {
        try { await close(); }
        finally {
            process.off("SIGINT", sigint);
            process.off("SIGTERM", sigterm);
        }
    });

    await lab.start();
    const owners = ["A", "B"].map((replica) => readFileSync(join(controls, replica + "-owner"), "utf8"));
    assert.notEqual(owners[0], owners[1], "replicas have different process owners");
    assert.ok(owners.every((owner) => owner !== "00000000-0000-0000-0000-000000000000"));
    const replicas = ["A", "B"];
    const sql = (statement) => lab.db.sql(statement);
    const exists = (name) => existsSync(join(controls, name));
    const signal = (name) => writeFileSync(join(controls, name), "");
    const observe = (name) => until(name, () => exists(name), 8_000);
    const activeRuns = () => sql("SELECT job FROM job_runs WHERE outcome IS NULL ORDER BY job");

    const runTests = (args, url, env = {}) => exec(bin, ["--ignored", ...args], {
        timeout: 55_000,
        env: {
            ...process.env,
            DATA_FOLDER: scratch,
            DATABASE_MAX_CONNS: "4",
            DATABASE_MIN_CONNS: "1",
            DATABASE_TIMEOUT: "2",
            VW_JOB03_TEST_DATABASE_URL: url,
            ...env,
        },
    });

    await t.test("store contract against the writer", async () => {
        const { stdout } = await runTests([module + "job03_", "--skip", "job03_lab_replica"], lab.db.url("contract"));
        assert.match(stdout, /7 passed; 0 failed/);
        lab.event("job-03-store-contract", { passed: 7 });
    });

    await t.test("connection loss before and after commit", async (ctx) => {
        await sql("INSERT INTO job_schedule_cursors VALUES ('event-cleanup', '2026-06-15 09:59:59+00')");
        const proxy = await PostgresProxy.start(lab.db.url("claim-fault"));
        ctx.after(() => proxy.stop());
        for (const [point, mode, statement, runs] of [
            ["before", "cut", /^UPDATE job_schedule_cursors /, "0"],
            ["after", "cut-after", /^COMMIT$/, "1"],
        ]) {
            const fault = proxy.interrupt(mode, statement);
            const { stdout } = await runTests(["--exact", module + "lab_claim_connection_loss"], proxy.url,
                { VW_JOB03_CUT_POINT: point });
            assert.match(stdout, /1 passed; 0 failed/);
            assert.equal(fault.fired, true);
            if (point === "after") assert.equal(fault.completed, "COMMIT");
            assert.equal(await sql("SELECT count(*) FROM job_runs WHERE job = 'event-cleanup' AND outcome IS NULL"), runs);
            assert.equal(await sql("SELECT (evaluated_through >= '2026-06-15 10:00:00+00')::int " +
                "FROM job_schedule_cursors WHERE job = 'event-cleanup'"), runs);
            lab.event("job-03-claim-connection-loss", { point, runRows: Number(runs), handlerCalls: 0 });
        }
        await sql("DELETE FROM job_runs WHERE job = 'event-cleanup'; DELETE FROM job_schedule_cursors WHERE job = 'event-cleanup'");
    });

    await t.test("one committed claim and overlapping handlers", async () => {
        await sql("INSERT INTO job_schedule_cursors VALUES " +
            "('purge-sends', '2026-06-15 09:59:59+00'), ('purge-trashed-ciphers', '2026-06-15 09:59:59+00')");
        // Hold the winning INSERT before it can commit. Observe the other process return a
        // no-op while that transaction is still open.
        await sql("CREATE FUNCTION job03_hold_insert() RETURNS trigger LANGUAGE plpgsql AS $$ " +
            "BEGIN IF NEW.job = 'purge-sends' THEN PERFORM pg_advisory_xact_lock(43003::bigint); END IF; " +
            "RETURN NEW; END $$; CREATE TRIGGER job03_hold BEFORE INSERT ON job_runs " +
            "FOR EACH ROW EXECUTE FUNCTION job03_hold_insert()");
        const gateScope = "application_name = 'job03-gate'";
        const gate = lab.db.sql("SELECT pg_advisory_lock(43003::bigint); SELECT pg_sleep(30)", {
            application: "job03-gate", timeout: 32_000,
        }).then(() => false, () => true);
        let loser;
        try {
            await until("fixture insert gate is held", async () =>
                await sql("SELECT count(*) FROM pg_stat_activity WHERE " + gateScope + " AND wait_event = 'PgSleep'") === "1",
            8_000);
            signal("poll");
            await until("a replica is blocked before its run can commit", async () =>
                await sql("SELECT count(*) FROM pg_stat_activity WHERE application_name IN ('vw-A', 'vw-B') " +
                    "AND wait_event = 'advisory' AND query LIKE 'INSERT INTO job_runs%'") === "1", 8_000);
            loser = await until("the other replica skips the locked cursor", () =>
                replicas.find((replica) => exists(replica + "-polled")), 8_000);
            assert.equal(await activeRuns(), "");
            assert.ok(replicas.every((replica) => !exists(replica + "-purge-sends-started")));
            lab.event("job-03-concurrent-polls", { contenders: replicas, noOp: loser, committedBeforeRelease: 0 });
        } finally {
            await sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE " + gateScope);
            assert.equal(await gate, true);
        }
        const winner = replicas.find((replica) => replica !== loser);
        await observe(winner + "-purge-sends-started");
        assert.equal(await activeRuns(), "purge-sends");
        assert.equal(await sql("SELECT count(*) FROM job_runs WHERE generation = 1 AND owner IS NOT NULL " +
            "AND occurrence = '2026-06-15 10:00:00+00' AND partition IS NULL"), "1");

        signal(winner + "-poll-independent");
        await observe(winner + "-purge-trashed-ciphers-started");
        const active = await activeRuns();
        assert.deepEqual(active.split("\n"), ["purge-sends", "purge-trashed-ciphers"]);
        assert.ok(!exists(loser + "-purge-sends-started"));
        assert.ok(!exists(loser + "-purge-trashed-ciphers-started"));
        assert.equal(await sql("SELECT count(DISTINCT owner) FROM job_runs"), "1");
        lab.event("job-03-overlap", { replica: winner, active: active.split("\n") });

        signal("release-purge-trashed-ciphers");
        signal("release-purge-sends");
        await observe(winner + "-done");
        const snapshot = () => sql("SELECT 'run ' || xmin || ' ' || job_runs::text FROM job_runs UNION ALL " +
            "SELECT 'cursor ' || xmin || ' ' || job_schedule_cursors::text FROM job_schedule_cursors ORDER BY 1");
        const before = await snapshot();
        signal(loser + "-poll-independent");
        await observe(loser + "-done");
        assert.equal(await snapshot(), before);
        assert.equal(await sql("SELECT count(*) FROM job_runs WHERE outcome = 'completed'"), "2");
        lab.event("job-03-duplicate-polls", { completed: 2, unchanged: true });
    });

    if (process.env.VW_JOB03_PREVIOUS_BIN) {
        await t.test("an older standalone binary starts on the migrated database", async (ctx) => {
            process.env.VW_BASELINE_BIN = process.env.VW_JOB03_PREVIOUS_BIN;
            const { Server } = await import("../standalone-baseline/lib.mjs?job03-previous");
            process.env.VW_BASELINE_BIN = wrapper;
            const server = await Server.start({ DATABASE_URL: lab.db.url("older"), JOB_POLL_INTERVAL_MS: "0" });
            ctx.after(() => server.stop());
            assert.doesNotMatch(server.log, /migrations that this version of Vaultwarden doesn't know/);
            assert.equal(await sql("SELECT count(*) FROM job_runs WHERE outcome = 'completed'"), "2");
            lab.event("job-03-standalone-rollback", { stillServes: true, historyRows: 2 });
        });
    }
});
