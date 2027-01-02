import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { promisify } from "node:util";

const exec = promisify(execFile);
const module = "jobs::postgresql::tests::job04::";
const shellArg = (value) => "'" + value.replaceAll("'", "'\\''") + "'";
// The lease of the replicas, a tenth of that in production. See TENTH in src/jobs/postgresql/tests/job04.rs.
const LEASE_MS = 6_000;

// Between replica A and PostgreSQL. "refuse" drops all connections and accepts no other. "stall" keeps them, but what
// is sent only arrives once the network is back, like the packets of a host that is cut off for a while.
class Network {
    #pairs = new Set();
    #mode = "up";

    async start(port) {
        this.server = createServer((client) => {
            if (this.#mode === "refuse") return client.destroy();
            const upstream = connect(port, "127.0.0.1");
            const pair = [client, upstream];
            this.#pairs.add(pair);
            const end = () => { pair.forEach((socket) => socket.destroy()); this.#pairs.delete(pair); };
            for (const [from, to] of [pair, [upstream, client]]) {
                from.setNoDelay(true);
                from.on("data", (data) => to.write(data));
                from.on("error", end);
                from.on("close", end);
            }
            if (this.#mode === "stall") pair.forEach((socket) => socket.pause());
        });
        await new Promise((done, failed) => this.server.once("error", failed).listen(0, "127.0.0.1", done));
        return this.server.address().port;
    }

    set(mode) {
        this.#mode = mode;
        for (const pair of this.#pairs) {
            for (const socket of pair) {
                if (mode === "refuse") socket.destroy();
                else if (mode === "stall") socket.pause();
                else socket.resume();
            }
        }
    }

    async stop() {
        this.set("refuse");
        await new Promise((done) => this.server.close(done));
    }
}

// Two replicas with the jobs of `lab_replica`, and what controls them
async function start(t, settings = {}, options = {}) {
    assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL vaultwarden test binary");
    const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
    const scratch = mkdtempSync(join(tmpdir(), "vw-job04-"));
    const wrapper = join(scratch, "vaultwarden");
    const controls = join(scratch, "controls");
    mkdirSync(controls);
    writeFileSync(wrapper, "#!/bin/sh\nexec " + shellArg(bin) + " --exact " + module +
        "lab_replica --ignored --nocapture\n", { mode: 0o700 });
    process.env.VW_BASELINE_BIN = wrapper;
    const { Lab } = await import("./lab.mjs");
    const { until } = await import("../standalone-baseline/lib.mjs");
    const lab = new Lab({ VW_JOB04_CONTROLS: controls, JOB_POLL_INTERVAL_MS: "0", ...(process.env.VW_BUS05_CAPTURE && {VW_BUS05_CAPTURE:process.env.VW_BUS05_CAPTURE}), ...settings }, options);
    const network = new Network();
    let closing;
    const close = () => closing ??= (async () => {
        try { await lab.close(); }
        finally { if (network.server) await network.stop(); }
    })();
    const interrupt = (code) => void close().then(() => process.exit(code), () => process.exit(1));
    const sigint = () => interrupt(130);
    const sigterm = () => interrupt(143);
    process.on("SIGINT", sigint);
    process.on("SIGTERM", sigterm);
    process.once("exit", (code) => {
        rmSync(scratch, { recursive: true, force: true });
        if (!code && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        else process.stderr.write("JOB-04 evidence at " + lab.evidence + "\n");
    });
    t.after(async () => {
        try { await close(); }
        finally {
            process.off("SIGINT", sigint);
            process.off("SIGTERM", sigterm);
        }
    });

    await lab.start();
    const sql = (statement, where) => lab.db.sql(statement, where);
    await sql("CREATE TABLE job04_effects (job TEXT, owner UUID, generation BIGINT, step TEXT, stored TIMESTAMPTZ DEFAULT clock_timestamp())");
    const control = (name) => join(controls, name);
    const signal = (name) => writeFileSync(control(name), "");
    const silence = (name) => rmSync(control(name), { force: true });
    const read = (name) => readFileSync(control(name), "utf8");
    const observe = (name, timeout = 8_000) => until(name, () => existsSync(control(name)), timeout);
    const due = (job) => sql(`INSERT INTO job_schedule_cursors VALUES ('${job}', '2026-06-15 09:59:59+00')
        ON CONFLICT (job) DO UPDATE SET evaluated_through = excluded.evaluated_through`);
    const current = (job) => sql(`SELECT generation || ' ' || owner || ' ' || coalesce(outcome, 'current') FROM job_runs WHERE job = '${job}'`);
    const effects = async (job) => (await sql(`SELECT generation || ' ' || step FROM job04_effects WHERE job = '${job}' ORDER BY generation, step`))
        .split("\n");
    const owner = (replica) => read(`${replica}-owner`);
    // Has A take the run of this job and freezes it there, once PostgreSQL says that its session is in this state
    const stall = async (job, state) => {
        await due(job);
        signal(`A-poll-${job}`);
        await observe(`A-${job}-g1-started`);
        const pid = read(`A-${job}-g1-started`);
        await until(`${job} is stuck`, async () => await sql(`SELECT count(*) FROM pg_stat_activity WHERE pid = ${pid} AND ${state}`) === "1", 8_000);
    };
    return { bin, scratch, lab, network, until, sql, control, signal, silence, read, observe, due, current, effects, owner, stall };
}

test("JOB-04 leases on two replicas", { timeout: 240_000 }, async (t) => {
    const { bin, scratch, lab, network, until, sql, control, signal, silence, read, observe, due, current, effects, owner, stall } = await start(t);
    const { PostgresProxy } = await import("../standalone-baseline/pg-proxy.mjs");

    const runTest = (name, url, env = {}, timeout = 60_000) => exec(bin, ["--ignored", ...name], {
        timeout,
        env: {
            ...process.env, DATA_FOLDER: scratch, DATABASE_MAX_CONNS: "4", DATABASE_MIN_CONNS: "1", DATABASE_TIMEOUT: "2",
            VW_JOB03_TEST_DATABASE_URL: url, ...env,
        },
    });

    // Takes a minute, so it runs next to the others
    const production = runTest(["--exact", module + "lab_an_active_statement_ends_with_the_lease_of_production"],
        lab.db.url("production"), {}, 120_000).catch((error) => error);

    await t.test("lease contract against the writer", async () => {
        const { stdout } = await runTest([module + "job04_"], lab.db.url("contract"));
        assert.match(stdout, /20 passed; 0 failed/);
        lab.event("job-04-lease-contract", { passed: 16 });
    });

    await t.test("every handler writes only under its claim", async () => {
        const data = join(scratch, "handlers");
        mkdirSync(join(data, "mail"), { recursive: true });
        const sendmail = join(data, "sendmail");
        // The test holds up a mail with this file
        writeFileSync(sendmail, `#!/bin/sh\n/bin/cat > ${shellArg(join(data, "mail"))}/$$\n` +
            `while [ -e ${shellArg(join(data, "hold"))} ]; do /bin/sleep 0.05; done\n`);
        chmodSync(sendmail, 0o700);
        await sql("CREATE DATABASE job04_handlers", { database: "postgres" });
        const { stdout } = await runTest(["--exact", module + "lab_every_handler_writes_only_under_its_claim"], "", {
            DATA_FOLDER: data, DATABASE_URL: lab.db.url("handlers", "job04_handlers"), ENV_FILE: "/dev/null",
            ORG_EVENTS_ENABLED: "true", EVENTS_DAYS_RETAIN: "1", TRASH_AUTO_DELETE_DAYS: "1",
            USE_SENDMAIL: "true", SENDMAIL_COMMAND: sendmail, SMTP_FROM: "server@example.com",
        });
        assert.match(stdout, /1 passed; 0 failed/);
        lab.event("job-04-handlers", { handlers: 10 });
    });

    await t.test("connection loss before and after the commit", async (ctx) => {
        const [before, after] = ["11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222"];
        const row = () => sql("SELECT xmin || ' ' || job_runs::text FROM job_runs WHERE job = 'purge-duo-contexts'");
        const state = () => sql("SELECT generation || ' ' || coalesce(outcome, 'current') || ' ' || " +
            "(lease_expires_at > clock_timestamp() + interval '30 s') FROM job_runs WHERE job = 'purge-duo-contexts'");
        const expire = () => sql("UPDATE job_runs SET lease_expires_at = clock_timestamp() WHERE job = 'purge-duo-contexts'");
        const proxy = await PostgresProxy.start(lab.db.url("lease-fault"));
        ctx.after(() => proxy.stop());
        const operate = async (operation, as, expected, url = proxy.url) => {
            const { stdout } = await runTest(["--exact", module + "lab_connection_loss"], url,
                { VW_JOB04_OPERATION: operation, VW_JOB04_OWNER: as, VW_JOB04_EXPECTED: expected });
            assert.match(stdout, /1 passed; 0 failed/);
        };
        for (const [operation, mode, statement, expected, outcome] of [
            ["recover", "cut", /^WITH expired /, "Err(Unavailable)", undefined],
            ["recover", "cut", /^COMMIT$/, "Err(Ambiguous)", undefined],
            ["recover", "cut-after", /^COMMIT$/, "Err(Ambiguous)", "2 current true"],
            ["renew", "cut", /^UPDATE job_runs /, "Err(Unavailable)", undefined],
            ["renew", "cut", /^COMMIT$/, "Err(Ambiguous)", undefined],
            ["renew", "cut-after", /^COMMIT$/, "Err(Ambiguous)", "1 current true"],
            ["complete", "cut", /^UPDATE job_runs /, "Err(Unavailable)", undefined],
            ["complete", "cut", /^COMMIT$/, "Err(Ambiguous)", undefined],
            ["complete", "cut-after", /^COMMIT$/, "Err(Ambiguous)", "1 completed false"],
        ]) {
            const taking = operation === "recover";
            await sql(`DELETE FROM job_runs WHERE job = 'purge-duo-contexts'; INSERT INTO job_runs (job, occurrence, owner, lease_expires_at)
                VALUES ('purge-duo-contexts', '2026-06-15 10:00:00+00', '${before}', clock_timestamp() + interval '${taking ? 0 : 25} s')`);
            const prepared = await row();
            const fault = proxy.interrupt(mode, statement);
            await operate(operation, taking ? after : before, expected);
            assert.equal(fault.fired, true);
            if (mode === "cut-after") assert.equal(fault.completed, "COMMIT");
            if (outcome) assert.equal(await state(), outcome, `${operation} ${mode}`);
            else assert.equal(await row(), prepared, `${operation} ${mode} ${statement}`);
            lab.event("job-04-connection-loss", { operation, mode, statement: statement.source, expected, changed: Boolean(outcome) });

            // Whoever comes next, once the claim has expired
            await expire();
            await operate("recover", after, "Ok(())", lab.db.url("lease-next"));
            const generation = { "recover cut-after": 3, "complete cut-after": 1 }[`${operation} ${mode}`] ?? 2;
            assert.match(await state(), operation === "complete" && mode === "cut-after" ? /^1 completed / : new RegExp(`^${generation} completed `));
        }
        await sql("DELETE FROM job_runs WHERE job = 'purge-duo-contexts'");
    });

    await t.test("a worker that is paused past its expiry is rejected when it resumes", async () => {
        await due("purge-sends");
        signal("A-poll-purge-sends");
        await observe("A-purge-sends-g1-started");
        await lab.replicaFault("A", "pause");
        const expiry = await sql("SELECT lease_expires_at FROM job_runs WHERE job = 'purge-sends'");
        signal("B-poll-purge-sends");
        assert.equal(await current("purge-sends"), `1 ${owner("A")} current`);
        await observe("B-purge-sends-g2-started", LEASE_MS + 6_000);
        assert.equal(await sql(`SELECT claimed_at >= '${expiry}' AND claimed_at < '${expiry}'::timestamptz + interval '5 s'
            FROM job_runs WHERE job = 'purge-sends'`), "t", "taken over once it had expired, and not before");
        assert.equal(await current("purge-sends"), `2 ${owner("B")} current`);

        signal("A-purge-sends-g1-go");
        await lab.replicaFault("A", "resume");
        await observe("A-purge-sends-g1-attempts");
        const attempts = read("A-purge-sends-g1-attempts").split("\n");
        assert.deepEqual(attempts, ["progress Err(Stale)", "completion Err(Stale)", "failure Err(Stale)",
            "write false", "writes false", "external false", "own lease false"]);
        assert.equal(await current("purge-sends"), `2 ${owner("B")} current`, "the run is that of B");
        signal("B-purge-sends-g2-go");
        await until("B completes the run", async () => await current("purge-sends") === `2 ${owner("B")} completed`, 8_000);
        assert.deepEqual(await effects("purge-sends"), ["1 first", "2 first", "2 second"]);
        const { log } = lab.server("A");
        assert.match(log, /Scheduled job PurgeSends of .* has to stop as generation 1: /);
        assert.match(log, /a write was rejected, as the claim has expired or was taken over/);
        assert.match(log, /Scheduled job PurgeSends has lost its claim, so its outcome is not recorded/);
        assert.match(lab.server("B").log, new RegExp(`Taking over scheduled job PurgeSends of .* from process ${owner("A")} as generation 2`));
        for (const replica of ["A", "B"]) {
            const { username, password } = new URL(lab.db.url(replica));
            assert.doesNotMatch(lab.server(replica).log, new RegExp(`postgres(ql)?://|${username}:${password}`), "the log has no credentials");
        }
        lab.event("job-04-paused-worker", { attempts, outcome: "completed", generation: 2, effects: await effects("purge-sends") });
    });

    await t.test("a worker that is paused inside of a transaction doesn't keep its run", async (ctx) => {
        // As the replicas do, but with nothing of a job
        const decoy = sql("BEGIN; SELECT pg_advisory_xact_lock_shared(1, 1); SELECT pg_sleep(20); COMMIT", { timeout: 40_000, application: "decoy" });
        await sql("CREATE TABLE job04_gates AS SELECT generate_series(1, 2) AS id");
        const holders = [[1, 5], [2, 60]].map(([id, seconds]) => sql(`BEGIN; SELECT 1 FROM job04_gates WHERE id = ${id} FOR UPDATE; SELECT pg_sleep(${seconds})`,
            { timeout: 70_000, application: `gate-${id}` }).catch(() => undefined));
        await until("both locks are held", async () => await sql("SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'gate-%' AND wait_event = 'PgSleep'") === "2");
        for (const [job, state] of [
            ["purge-incomplete-sso-auth", "wait_event_type = 'Lock'"],
            ["purge-sends-otp", "wait_event = 'PgSleep'"],
            ["purge-trashed-ciphers", "state = 'idle in transaction'"],
        ]) await stall(job, state);
        await lab.replicaFault("A", "pause");
        const [second] = (await sql("SELECT pid FROM pg_stat_activity WHERE application_name = 'gate-2'")).split("\n");
        await until("the second lock is waited for", async () =>
            await sql(`SELECT ${second} = ANY(pg_blocking_pids(${read("A-purge-incomplete-sso-auth-g1-started")}))`) === "t", 10_000);
        const jobs = ["purge-trashed-ciphers", "purge-sends-otp", "purge-incomplete-sso-auth"];
        for (const job of jobs) {
            await ctx.test(job, async () => {
                assert.equal(await sql(`SELECT count(*) FROM pg_stat_activity WHERE pid = ${read(`A-${job}-g1-started`)}`), "1", "nothing else has ended it");
                const expiry = await sql(`SELECT lease_expires_at FROM job_runs WHERE job = '${job}'`);
                const from = await sql("SELECT clock_timestamp()");
                signal(`B-poll-${job}`);
                await observe(`B-${job}-g2-started`, LEASE_MS + 6_000);
                // B looks each half second
                const late = Number(await sql(`SELECT extract(epoch FROM claimed_at - greatest('${expiry}'::timestamptz, '${from}')) * 1000 FROM job_runs WHERE job = '${job}'`));
                assert.ok(late >= 0 && late < 2_000, `taken over ${late} ms after it could be`);
                assert.equal(await current(job), `2 ${owner("B")} current`);
                lab.event("job-04-stalled-worker", { job, takenAfterMs: Math.round(late) });
            });
        }
        for (const job of jobs) signal(`A-${job}-g1-go`);
        await lab.replicaFault("A", "resume");
        for (const job of jobs) {
            await observe(`A-${job}-g1-result`);
            assert.equal(read(`A-${job}-g1-result`), "rejected");
            signal(`B-${job}-g2-go`);
            await until("B completes the run", async () => await current(job) === `2 ${owner("B")} completed`, 8_000);
            assert.deepEqual(await effects(job), ["2 first", "2 second"]);
        }
        assert.match(lab.server("B").log, /Ended 1 database session\(s\) of scheduled job PurgeSendsOtp, whose claim has expired/);
        await decoy;
        await sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'gate-2'");
        await Promise.all(holders);
    });

    await t.test("a worker that can't reach the database takes no work", async (ctx) => {
        const url = new URL(lab.db.url("A"));
        url.port = String(await network.start(Number(url.port)));
        await lab.replicaFault("A", "restart", { DATABASE_URL: url.href });
        signal("A-poll-purge-auth-requests");
        for (const mode of ["refuse", "stall"]) {
            await ctx.test(mode, async () => {
                const a = owner("A");
                // Only one polls while the other has to take runs, as the first to poll after a second starts gets them all
                silence("B-poll-event-cleanup");
                silence("B-poll-purge-auth-requests");
                for (const name of ["A-event-cleanup-g1-started", "A-event-cleanup-g1-stopped", "B-event-cleanup-g2-started",
                    "B-event-cleanup-g2-go"]) silence(name);
                await sql("DELETE FROM job_runs WHERE job = 'event-cleanup'; DELETE FROM job04_effects WHERE job = 'event-cleanup'");
                await due("event-cleanup");
                signal("A-poll-event-cleanup");
                await observe("A-event-cleanup-g1-started");
                await until("A takes runs", async () =>
                    Number(await sql(`SELECT count(*) FROM job_runs WHERE job = 'purge-auth-requests' AND owner = '${a}'`)) > 0, 8_000);

                network.set(mode);
                const cut = await sql("SELECT clock_timestamp()");
                signal("B-poll-event-cleanup");
                signal("B-poll-purge-auth-requests");
                await observe("B-event-cleanup-g2-started", LEASE_MS + 6_000);
                assert.ok(existsSync(control("A-event-cleanup-g1-stopped")), "A stops before B starts");
                const [stopped, started] = ["A-event-cleanup-g1-stopped", "B-event-cleanup-g2-started"].map((name) => statSync(control(name)).mtimeMs);
                assert.ok(stopped < started);
                const taken = (by, since) => sql(`SELECT count(*) FROM job_runs WHERE owner = '${by}' AND claimed_at > '${since}'`).then(Number);
                assert.equal(await taken(a, cut), 0);
                assert.ok(await taken(owner("B"), cut) >= 3, "B goes on with the runs of the other job");
                assert.ok(lab.server("A").pid, "A is still there");
                const failures = (lab.server("A").log.match(/Could not claim scheduled job/g) ?? []).length;
                assert.ok(failures > 0);

                const back = await sql("SELECT clock_timestamp()");
                network.set("up");
                silence("B-poll-purge-auth-requests");
                await until("A takes runs again", async () => await taken(a, back) > 0, 15_000);
                signal("B-event-cleanup-g2-go");
                await until("B completes the run", async () => await current("event-cleanup") === `2 ${owner("B")} completed`, 8_000);
                assert.deepEqual(await effects("event-cleanup"), ["1 first", "2 first", "2 second"]);
                assert.equal(await sql(`SELECT count(*) FROM job04_effects WHERE owner = '${a}' AND stored BETWEEN '${cut}' AND '${back}'`), "0");
                lab.event("job-04-partition", { mode, stoppedBeforeTakeoverMs: Math.round(started - stopped), takenWhileCutOff: 0, failures });
            });
        }
        await until("no run is left behind", async () => {
            silence("A-poll-purge-auth-requests");
            return Number(await sql("SELECT count(*) FROM job_runs WHERE outcome IS NULL AND lease_expires_at > clock_timestamp()")) === 0;
        }, LEASE_MS + 2_000);
        assert.equal(await sql("SELECT count(*) FROM (SELECT 1 FROM job_runs GROUP BY job, occurrence, partition HAVING count(*) > 1) AS twice"), "0");
    });

    await t.test("a handler that is stuck in a statement loses its run on time with the times of production", async () => {
        const { stdout } = await production;
        assert.match(stdout, /1 passed; 0 failed/);
        lab.event("job-04-production-times", { releasedWithinMs: 500 });
    });
});

// PostgreSQL 18 on both sides, in one container. The old writer is fenced before the other one is promoted, as DB-07 asks for.
test("JOB-04 takeover on a new writer", { timeout: 180_000 }, async (t) => {
    const { lab, until, sql, signal, read, observe, current, effects, owner, stall } =
        await start(t, { VW_JOB04_DEPLOYMENT: "1" }, { postgresPair: true });
    const { WriterPair } = await import("./writer-pair.mjs");
    const pair = new WriterPair(lab.db);
    await pair.seed();
    const jobs = ["purge-sends-otp", "purge-trashed-ciphers"];
    await stall("purge-sends-otp", "wait_event = 'PgSleep'");
    await stall("purge-trashed-ciphers", "state = 'idle in transaction'");
    await lab.replicaFault("A", "pause");
    const before = Object.fromEntries(await Promise.all(jobs.map(async (job) => [job, await current(job)])));
    for (const job of jobs) assert.equal(before[job], `1 ${owner("A")} current`);

    await pair.stopPrimary();
    await pair.promote();
    for (const job of jobs) assert.equal(await current(job), before[job], "the new writer has the claim");
    const from = await sql("SELECT clock_timestamp()");
    for (const job of jobs) signal(`B-poll-${job}`);
    for (const job of jobs) {
        await observe(`B-${job}-g2-started`, LEASE_MS + 6_000);
        const late = Number(await sql(`SELECT extract(epoch FROM claimed_at - '${from}') * 1000 FROM job_runs WHERE job = '${job}'`));
        assert.equal(await current(job), `2 ${owner("B")} current`);
        lab.event("job-04-takeover-on-new-writer", { job, afterPromotionMs: Math.round(late) });
    }

    // The old writer, on its own: no replica gets to it
    await pair.postgres(`pg_ctl -D "$PGDATA" -l /tmp/job04-old.log -o '-p 5432 -c shared_buffers=32MB' -w start`);
    for (const job of jobs) {
        assert.equal(await sql(`SELECT generation || ' ' || owner || ' ' || coalesce(outcome, 'current') FROM job_runs WHERE job = '${job}'`, { port: 5432 }), before[job]);
    }
    assert.equal(await sql("SELECT count(*) FROM job04_effects", { port: 5432 }), "0", "nothing of the stalled worker is stored there");
    await pair.postgres(`pg_ctl -D "$PGDATA" -m fast -w stop`);

    for (const job of jobs) signal(`A-${job}-g1-go`);
    await lab.replicaFault("A", "resume");
    for (const job of jobs) {
        await observe(`A-${job}-g1-result`);
        assert.equal(read(`A-${job}-g1-result`), "rejected");
        signal(`B-${job}-g2-go`);
        await until("B completes the run", async () => await current(job) === `2 ${owner("B")} completed`, 8_000);
        assert.deepEqual(await effects(job), ["2 first", "2 second"], "nor here");
    }
});
