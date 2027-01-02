import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { connect } from "node:net";
import { join, resolve } from "node:path";
import test from "node:test";
import { promisify } from "node:util";

const loginJob = "send-incomplete-2fa-notifications";
const timeoutJob = "emergency-request-timeout";
const reminderJob = "emergency-notification-reminder";
const sendJob = "purge-sends";
const trashJob = "purge-trashed-ciphers";
const eventJob = "event-cleanup";
const grantor = "grantor@example.com";
const grantee = "grantee@example.com";
const other = "other@example.com";
const addr = (email) => `RCPT TO:<${email}>`;
const shellArg = (value) => "'" + value.replaceAll("'", "'\\''") + "'";

test("JOB-05 retries and effects on two PostgreSQL workers", { timeout: 180_000 }, async (t) => {
    assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL vaultwarden test executable");
    const scratch = mkdtempSync(join(tmpdir(), "vw-job05-"));
    const controls = join(scratch, "controls");
    mkdirSync(controls);
    const wrapper = join(scratch, "vaultwarden");
    const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
    writeFileSync(wrapper, "#!/bin/sh\nexec " + shellArg(bin) +
        " --exact jobs::postgresql::tests::job05::lab_replica --ignored --nocapture\n", { mode: 0o700 });
    process.env.VW_BASELINE_BIN = wrapper;
    const { Lab } = await import("./lab.mjs");
    const { until } = await import("../standalone-baseline/lib.mjs");
    const { PostgresProxy } = await import("../standalone-baseline/pg-proxy.mjs");
    const lab = new Lab({
        VW_JOB05_CONTROLS: controls, JOB_POLL_INTERVAL_MS: "0", SMTP_TIMEOUT: "1",
        TRASH_AUTO_DELETE_DAYS: "1", EVENTS_DAYS_RETAIN: "1", ORG_EVENTS_ENABLED: "true",
    });
    t.after(async () => {
        try { await lab.close(); }
        finally {
            rmSync(scratch, { force: true, recursive: true });
            if (!lab.keepEvidence) rmSync(lab.evidence, { force: true, recursive: true });
        }
    });
    await lab.start();
    const sql = (statement) => lab.db.sql(statement);
    const flag = (replica, job) => join(controls, `${replica}-${job}`);
    const start = (replica, job, mode = "") => {
        const target = flag(replica, job);
        writeFileSync(target + ".new", mode);
        renameSync(target + ".new", target);
    };
    const stop = (replica, job) => rmSync(flag(replica, job), { force: true });
    const row = (job) => sql(`SELECT generation || ':' || COALESCE(outcome, CASE WHEN retry_at IS NULL
        THEN 'running' ELSE 'retry' END) FROM job_runs WHERE job = '${job}'`);
    const wait = async (job, outcome) => {
        try {
            await until(`${job} reaches ${outcome}`, async () => (await row(job)) === outcome, 15_000);
        } catch (cause) {
            throw new Error(`${job} did not reach ${outcome}, last state was "${await row(job)}"`, { cause });
        }
    };
    const due = (...jobs) => sql("INSERT INTO job_schedule_cursors VALUES " +
        jobs.map((job) => `('${job}', '2026-06-15 09:59:59+00')`).join(", "));
    const seedLogin = (who, device) => sql(`INSERT INTO twofactor_incomplete
        (user_uuid, device_uuid, device_name, login_time, ip_address)
        SELECT uuid, '${device}', 'fixture', now() - interval '1 hour', '192.0.2.1' FROM users WHERE email = '${who}'`);
    const seedRecovery = (id, elapsed, days = 7) => sql(`INSERT INTO emergency_access
        (uuid, grantor_uuid, grantee_uuid, atype, status, wait_time_days, recovery_initiated_at, updated_at, created_at)
        SELECT '${id}', grantor.uuid, grantee.uuid, 0, 3, ${days}, now() - interval '${elapsed} hours', now(), now()
        FROM users AS grantor CROSS JOIN users AS grantee
        WHERE grantor.email = '${grantor}' AND grantee.email = '${grantee}'`);
    const mails = (email) => lab.smtp.submissions.filter((mail) => mail.envelope.includes(addr(email)));
    const newOccurrence = async (job) => {
        await sql(`DELETE FROM job_runs WHERE job = '${job}'; DELETE FROM job_schedule_cursors WHERE job = '${job}'`);
        await due(job);
    };
    const changeRecovery = (id, action) => promisify(execFile)(
        bin, ["--ignored", "--exact", "jobs::postgresql::tests::job05::lab_change_recovery_through_model"], {
            timeout: 10_000,
            env: {
                ...process.env, ...lab.settings("B"), DATA_FOLDER: scratch, ENV_FILE: "/dev/null",
                VW_JOB05_FORCE_CANCEL_SELECTION: "1", VW_JOB05_RECOVERY: id, VW_JOB05_RECOVERY_ACTION: action,
            },
        },
    );
    async function reset() {
        for (const replica of ["A", "B"]) {
            for (const job of [loginJob, timeoutJob, reminderJob, trashJob, sendJob, eventJob]) stop(replica, job);
        }
        await sql(`TRUNCATE job_runs, job_schedule_cursors, job_pending_effects, emergency_access,
            twofactor_incomplete, event, ciphers, attachments, sends, sends_otp CASCADE`);
        lab.smtp.fault("ok");
        lab.smtp.submissions.length = 0;
    }

    await t.test("retry, coalescing, attempt deadline and upgrade contracts", async () => {
        const { stdout } = await promisify(execFile)(bin, ["--ignored", "jobs::postgresql::tests::job05::job05_"], {
            timeout: 30_000,
            env: {
                ...process.env, DATA_FOLDER: scratch, ENV_FILE: "/dev/null",
                DATABASE_URL: lab.db.url("job05-contract"), VW_JOB03_TEST_DATABASE_URL: lab.db.url("job05-contract"),
            },
        });
        assert.match(stdout, /4 passed; 0 failed/);
    });

    await t.test("incomplete login and timeout notice can duplicate after SMTP acceptance and worker death", async () => {
        for (const [job, table, where, mailCount] of [
            [loginJob, "twofactor_incomplete", "true", 2],
            [timeoutJob, "job_pending_effects", "OLD.kind = 'timeout-grantor'", 3],
        ]) {
            await reset();
            if (job === loginJob) await seedLogin(grantor, "11111111-1111-4111-8111-111111111111");
            else await seedRecovery("22222222-2222-4222-8222-222222222222", 192);
            await due(job);
            await sql(`CREATE FUNCTION hold_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF current_setting('application_name') = 'vw-A' AND ${where} THEN
                        PERFORM pg_sleep(60);
                    END IF;
                    RETURN OLD;
                END $$;
                CREATE TRIGGER hold_receipt BEFORE DELETE ON ${table} FOR EACH ROW EXECUTE FUNCTION hold_receipt()`);
            start("A", job);
            await until("SMTP accepted mail and replica A is blocked writing its receipt", async () =>
                mails(grantor).length === 1 && mails(grantor)[0].mode === "ok" &&
                await sql("SELECT count(*) FROM pg_stat_activity WHERE application_name = 'vw-A' AND wait_event = 'PgSleep'") === "1",
            8_000);
            await lab.replicaFault("A", "kill");
            stop("A", job);
            start("B", job);
            await wait(job, "2:completed");
            stop("B", job);
            assert.equal(lab.smtp.submissions.length, mailCount);
            assert.equal(mails(grantor).length, 2);
            assert.equal(await sql(`SELECT count(*) FROM ${table}`), "0");
            if (job === timeoutJob) assert.equal(await sql("SELECT status FROM emergency_access"), "4");
            lab.event("job-05-crash-after-submission", { job, accepted: mailCount, duplicateGrantor: 1 });
            await sql("DROP FUNCTION hold_receipt() CASCADE");
            await lab.replicaFault("A", "restart");
        }
    });

    await t.test("a paused holder cannot record an old receipt after takeover", async () => {
        await reset();
        await seedLogin(grantor, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
        await due(loginJob);
        await sql(`CREATE FUNCTION pause_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF current_setting('application_name') = 'vw-A' THEN PERFORM pg_sleep(60); END IF;
                RETURN OLD;
            END $$;
            CREATE TRIGGER pause_receipt BEFORE DELETE ON twofactor_incomplete FOR EACH ROW EXECUTE FUNCTION pause_receipt()`);
        start("A", loginJob);
        await until("first receipt is in progress", async () => mails(grantor).length === 1 &&
            await sql("SELECT count(*) FROM pg_stat_activity WHERE application_name = 'vw-A' AND wait_event = 'PgSleep'") === "1",
        8_000);
        await lab.replicaFault("A", "pause");
        try {
            stop("A", loginJob);
            start("B", loginJob);
            await wait(loginJob, "2:completed");
            stop("B", loginJob);
        } finally {
            await lab.replicaFault("A", "resume");
        }
        assert.equal(mails(grantor).length, 2);
        assert.equal(await row(loginJob), "2:completed");
        assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "0");
        await sql("DROP FUNCTION pause_receipt() CASCADE");
    });

    await t.test("a paused generation before submission cannot send after takeover", async () => {
        await reset();
        let logOffset;
        await seedLogin(grantor, "12111111-1111-4111-8111-111111111111");
        await due(loginJob);
        const gate = join(controls, "vw-A-hold-before-mail");
        writeFileSync(gate, "");
        start("A", loginJob);
        await until("reservation is committed before the sender's lease check",
            () => existsSync(join(controls, "vw-A-ready-before-mail")), 8_000);
        await lab.replicaFault("A", "pause");
        try {
            stop("A", loginJob);
            start("B", loginJob);
            await wait(loginJob, "2:completed");
            stop("B", loginJob);
        } finally {
            logOffset = lab.server("A").log.length;
            rmSync(gate, { force: true });
            await lab.replicaFault("A", "resume");
        }
        await until("old holder stops after its rejected refund", () =>
            lab.server("A").log.slice(logOffset).includes("its outcome is not recorded"), 5_000);
        assert.equal(mails(grantor).length, 1);
    });

    await t.test("unanswered SMTP submissions consume the same per-login budget across polls", async () => {
        await reset();
        await seedLogin(grantor, "33333333-3333-4333-8333-333333333333");
        await seedLogin(other, "44444444-4444-4444-8444-444444444444");
        await due(loginJob);
        const record = lab.smtp.record;
        lab.smtp.record = function (fields) {
            const entry = record.call(this, fields);
            if (fields.envelope.includes(addr(grantor))) entry.mode = "hang";
            return entry;
        };
        try {
            start("A", loginJob);
            for (const generation of [1, 2, 3]) {
                await wait(loginJob, generation === 3 ? "3:failed" : `${generation}:retry`);
                if (generation !== 3) await sql("UPDATE job_runs SET retry_at = clock_timestamp() WHERE retry_at IS NOT NULL");
            }
            stop("A", loginJob);
            assert.equal(mails(grantor).length, 3);
            assert.equal(mails(other).length, 1, "one bad relay response did not block the other user");
            assert.equal(await sql("SELECT attempts FROM job_pending_effects"), "3");
            await sql("TRUNCATE job_runs, job_schedule_cursors");
            await due(loginJob);
            start("B", loginJob);
            await wait(loginJob, "1:completed");
            stop("B", loginJob);
            assert.equal(mails(grantor).length, 3);
            assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "0");
            lab.smtp.record = record;
            await seedLogin(grantor, "33333333-3333-4333-8333-333333333333");
            await newOccurrence(loginJob);
            start("B", loginJob);
            await wait(loginJob, "1:completed");
            stop("B", loginJob);
            assert.equal(mails(grantor).length, 4, "the exhausted identity does not mute a later login");
        } finally {
            lab.smtp.record = record;
        }
    });

    await t.test("an incomplete-login alert survives three explicit SMTP rejections", async () => {
        await reset();
        await seedLogin(grantor, "12345678-1111-4111-8111-111111111111");
        await due(loginJob);
        lab.smtp.fault("fail");
        start("A", loginJob);
        for (const generation of [1, 2, 3]) {
            await wait(loginJob, generation === 3 ? "3:failed" : `${generation}:retry`);
            if (generation !== 3) await sql("UPDATE job_runs SET retry_at = clock_timestamp()");
        }
        stop("A", loginJob);
        assert.equal(await sql("SELECT attempts FROM job_pending_effects"), "0");
        assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "1");
        lab.smtp.fault("ok");
        await newOccurrence(loginJob);
        start("B", loginJob);
        await wait(loginJob, "1:completed");
        stop("B", loginJob);
        assert.equal(mails(grantor).filter((message) => message.mode === "ok").length, 1);
        assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "0");
    });

    for (const fault of ["DNS failure", "connect timeout"]) {
        await t.test(`an incomplete-login alert survives three ${fault}s`, async () => {
            await reset();
            let listener;
            const sockets = [];
            let host = "invalid..";
            let port = lab.smtp.port;
            try {
                if (fault === "connect timeout") {
                    // Freeze a listener and fill its tiny accept queue. Further TCP connects
                    // time out before SMTP; a server that merely withholds its greeting
                    // would instead exercise an ambiguous, already-established session.
                    listener = spawn(process.execPath, ["--input-type=module", "-e",
                        "import net from 'node:net'; const s = net.createServer(); " +
                        "s.listen({host:'127.0.0.1',port:0,backlog:1},()=>console.log(s.address().port));"],
                    { stdio: ["ignore", "pipe", "inherit"] });
                    port = Number(await new Promise((done, failed) => {
                        listener.once("error", failed);
                        listener.stdout.once("data", (data) => done(data.toString().trim()));
                        listener.once("exit", (code) => failed(new Error(`listener exited ${code}`)));
                    }));
                    listener.kill("SIGSTOP");
                    await until("SMTP listener is stopped", async () => {
                        const { stdout } = await promisify(execFile)("ps", ["-o", "state=", "-p", String(listener.pid)]);
                        return stdout.includes("T");
                    }, 5_000);
                    for (let index = 0; index < 32; index++) {
                        sockets.push(connect(port, "127.0.0.1").on("error", () => {}));
                    }
                    await until("TCP accept queue is occupied", () => sockets.some((socket) => !socket.connecting), 5_000);
                    host = "127.0.0.1";
                }
                await lab.replicaFault("A", "restart", { SMTP_HOST: host, SMTP_PORT: String(port) });
                await seedLogin(grantor, "12345678-2222-4222-8222-222222222222");
                await due(loginJob);
                const firstAttempt = performance.now();
                start("A", loginJob);
                for (const generation of [1, 2, 3]) {
                    await wait(loginJob, generation === 3 ? "3:failed" : `${generation}:retry`);
                    if (fault === "connect timeout" && generation === 1) {
                        assert.ok(performance.now() - firstAttempt >= 750, "TCP establishment waited for its timeout");
                    }
                    if (generation !== 3) await sql("UPDATE job_runs SET retry_at = clock_timestamp()");
                }
                stop("A", loginJob);
                assert.equal(await sql("SELECT attempts FROM job_pending_effects"), "0");
                assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "1");
                assert.equal(mails(grantor).length, 0);
                await lab.replicaFault("A", "restart", { SMTP_HOST: "127.0.0.1", SMTP_PORT: String(lab.smtp.port) });
                await newOccurrence(loginJob);
                start("A", loginJob);
                await wait(loginJob, "1:completed");
                stop("A", loginJob);
                assert.equal(mails(grantor).length, 1);
                assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "0");
            } finally {
                sockets.forEach((socket) => socket.destroy());
                if (listener?.pid && listener.exitCode === null && listener.signalCode === null) {
                    const exited = new Promise((done) => listener.once("exit", done));
                    listener.kill("SIGKILL");
                    await exited;
                }
            }
        });
    }

    await t.test("explicit SMTP rejection refunds attempts and preserves delivery after recovery", async () => {
        await reset();
        await seedRecovery("cccccccc-cccc-4ccc-8ccc-cccccccccccc", 192);
        await due(timeoutJob);
        const record = lab.smtp.record;
        lab.smtp.record = function (fields) {
            const entry = record.call(this, fields);
            if (fields.envelope.includes(addr(grantor))) entry.mode = "fail";
            return entry;
        };
        try {
            start("A", timeoutJob);
            for (const generation of [1, 2, 3]) {
                await wait(timeoutJob, generation === 3 ? "3:failed" : `${generation}:retry`);
                if (generation !== 3) await sql("UPDATE job_runs SET retry_at = clock_timestamp() WHERE retry_at IS NOT NULL");
            }
            stop("A", timeoutJob);
            assert.equal(mails(grantor).length, 3);
            assert.equal(mails(grantee).length, 1);
            assert.equal(await sql("SELECT status FROM emergency_access"), "4");
            assert.equal(await sql("SELECT attempts FROM job_pending_effects"), "0");
            lab.smtp.record = function (fields) {
                return Object.assign(record.call(this, fields), { replyDelay: 1250 });
            };
            await sql("TRUNCATE job_runs, job_schedule_cursors");
            await due(timeoutJob);
            start("B", timeoutJob);
            await wait(timeoutJob, "1:completed");
            stop("B", timeoutJob);
            assert.equal(mails(grantor).length, 4);
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "0");
        } finally {
            lab.smtp.record = record;
        }
    });

    await t.test("reminder evaluation approves overdue work and leaves delivery to the timeout worker", async () => {
        await reset();
        await seedRecovery("55555555-5555-4555-8555-555555555555", 192);
        await seedRecovery("66666666-6666-4666-8666-666666666666", 156);
        await seedRecovery("77777777-7777-4777-8777-777777777777", 192, 0);
        // The reminder runs first, even though the timeout scheduler is idle.
        await due(reminderJob, timeoutJob);
        start("A", reminderJob);
        await wait(reminderJob, "1:retry");
        assert.equal(await sql("SELECT status FROM emergency_access WHERE uuid LIKE '5555%'"), "4");
        assert.equal(await sql("SELECT count(*) FROM job_pending_effects WHERE kind LIKE 'timeout-%'"), "2");
        assert.equal(mails(grantor).length, 1, "a malformed recovery did not block the valid reminder");
        // A grantee can remove the approved relation after using it. The grantor still gets the historical notice.
        await sql("DELETE FROM emergency_access WHERE uuid LIKE '5555%'");
        start("B", timeoutJob);
        await wait(timeoutJob, "1:retry");
        assert.equal(mails(grantor).length, 2);
        assert.equal(mails(grantee).length, 0);
        assert.equal(await sql("SELECT count(*) FROM job_pending_effects WHERE kind LIKE 'timeout-%'"), "0");
    });

    await t.test("overlapping timeout and reminder workers send just one timeout pair with slow acknowledgements", async (ctx) => {
        await reset();
        await seedRecovery("dddddddd-dddd-4ddd-8ddd-dddddddddddd", 192);
        await seedRecovery("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee", 156);
        await seedRecovery("abababab-abab-4aba-8aba-abababababab", 192);
        await sql("UPDATE emergency_access SET recovery_initiated_at = NULL WHERE uuid LIKE 'abab%'");
        await due(reminderJob, timeoutJob);
        const record = lab.smtp.record;
        lab.smtp.record = function (fields) {
            return Object.assign(record.call(this, fields), { replyDelay: 1250 });
        };
        ctx.after(() => { lab.smtp.record = record; });
        start("A", reminderJob);
        start("B", timeoutJob);
        await Promise.all([wait(reminderJob, "1:completed"), wait(timeoutJob, "1:completed")]);
        assert.equal(await sql("SELECT count(*) FROM emergency_access WHERE status = 4"), "1");
        assert.equal(mails(grantor).length, 2, "one timeout and one reminder");
        assert.equal(mails(grantee).length, 1);
    });

    await t.test("current-state mail checks and receipts preserve newer logins and recoveries", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        await reset();
        await seedLogin(grantor, "ffffffff-ffff-4fff-8fff-ffffffffffff");
        await seedRecovery("99999999-9999-4999-8999-999999999999", 156);
        await due(loginJob, reminderJob);
        for (const [job, recheck, change] of [
            [loginJob, /FROM "twofactor_incomplete".*"device_uuid" =/s,
                "UPDATE twofactor_incomplete SET login_time = now() - interval '10 min', ip_address = '192.0.2.2'"],
            [reminderJob, /FROM "emergency_access".*"uuid" =/s,
                "UPDATE emergency_access SET last_notification_at = clock_timestamp()"],
        ]) {
            const held = proxy.interrupt("hold", recheck);
            start("A", job, "once");
            await until("mail candidate reaches its current-state lookup", () => held.fired, 8_000);
            await sql(change);
            proxy.clear();
            await wait(job, "1:completed");
            assert.equal(lab.smtp.submissions.length, 0);
        }

        await newOccurrence(loginJob);
        const loginReceipt = proxy.interrupt("hold", /^DELETE FROM "twofactor_incomplete"/);
        start("A", loginJob, "once");
        await until("accepted mail reaches its receipt", () => loginReceipt.fired, 8_000);
        await sql("UPDATE twofactor_incomplete SET login_time = now() - interval '10 min', ip_address = '192.0.2.3'");
        proxy.clear();
        await wait(loginJob, "1:completed");
        assert.equal(await sql("SELECT ip_address FROM twofactor_incomplete"), "192.0.2.3");

        for (const sameRecovery of [true, false]) {
            await sql("UPDATE emergency_access SET last_notification_at = NULL, wait_time_days = 7");
            await newOccurrence(reminderJob);
            const reminderReceipt = proxy.interrupt("hold", /^UPDATE "emergency_access".*"last_notification_at"/s);
            start("A", reminderJob, "once");
            await until("accepted reminder reaches its receipt", () => reminderReceipt.fired, 8_000);
            await sql(sameRecovery
                ? "UPDATE emergency_access SET updated_at = clock_timestamp(), wait_time_days = 8"
                : "UPDATE emergency_access SET recovery_initiated_at = now() - interval '181 hours', wait_time_days = 8");
            proxy.clear();
            await wait(reminderJob, "1:completed");
            assert.equal(await sql("SELECT last_notification_at IS NOT NULL FROM emergency_access"), sameRecovery ? "t" : "f");
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects WHERE kind = 'emergency-reminder'"),
                sameRecovery ? "0" : "1");
        }
        await lab.replicaFault("A", "restart");
    });

    await t.test("approval rechecks a changed deadline and a busy row does not block a reminder", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        await reset();
        await seedRecovery("12345678-dddd-4ddd-8ddd-dddddddddddd", 192);
        await due(timeoutJob, reminderJob);
        const lock = /FROM "emergency_access".*FOR UPDATE/s;
        const held = proxy.interrupt("hold", lock);
        start("A", timeoutJob, "once");
        await until("timeout candidate reaches the row lock", () => held.fired, 8_000);
        await sql("UPDATE emergency_access SET wait_time_days = 14");
        proxy.clear();
        await wait(timeoutJob, "1:completed");
        assert.equal(await sql("SELECT status FROM emergency_access"), "3");
        assert.equal(lab.smtp.submissions.length, 0);

        await sql("UPDATE emergency_access SET wait_time_days = 7");
        await seedRecovery("12345678-eeee-4eee-8eee-eeeeeeeeeeee", 156);
        const fault = proxy.interrupt("fail", lock);
        start("A", reminderJob, "once");
        await wait(reminderJob, "1:retry");
        assert.equal(fault.fired, true);
        assert.equal(mails(grantor).length, 1);
        assert.equal(await sql("SELECT count(*) FROM emergency_access WHERE status = 4"), "0");
        proxy.clear();
        await lab.replicaFault("A", "restart");
    });

    await t.test("aged unsent notices survive and grantor actions cancel them through the model", async () => {
        for (const action of ["keep", "reject", "remove-grantor", "remove-grantee"]) {
            await reset();
            const request = "12345678-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
            await seedRecovery(request, 192);
            await sql("UPDATE users SET updated_at = '2000-01-01' WHERE email IN ('grantor@example.com', 'grantee@example.com')");
            await due(reminderJob, timeoutJob);
            start("A", reminderJob);
            await wait(reminderJob, "1:completed");
            stop("A", reminderJob);
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "2");
            assert.equal(await sql("SELECT count(*) FROM users WHERE email = 'grantee@example.com' AND updated_at > '2000-01-01'"), "1");
            assert.equal(await sql("SELECT count(*) FROM users WHERE email = 'grantor@example.com' AND updated_at = '2000-01-01'"), "1");
            await sql("UPDATE job_pending_effects SET created_at = now() - interval '25 hours'");
            if (action === "keep") {
                await sql("UPDATE emergency_access SET updated_at = now() + interval '1 second'");
            } else {
                await changeRecovery(request, action);
            }
            const cancelled = action === "reject" || action === "remove-grantor";
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), cancelled ? "0" : "2");
            start("B", timeoutJob);
            await wait(timeoutJob, "1:completed");
            stop("B", timeoutJob);
            assert.equal(mails(grantor).length, cancelled ? 0 : 1);
            assert.equal(mails(grantee).length, action === "keep" ? 1 : 0);
        }
    });

    await t.test("mail age starts with the first reservation, and obsolete attempts are pruned", async () => {
        await reset();
        const device = "12345678-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        await seedLogin(grantor, device);
        await sql(`INSERT INTO job_pending_effects(kind,subject,object,version,attempts,first_attempt_at)
            SELECT 'incomplete-2fa',user_uuid,device_uuid,login_time,1,now() - interval '25 hours' FROM twofactor_incomplete
            UNION ALL
            SELECT 'incomplete-2fa',user_uuid,device_uuid,login_time - interval '1 hour',1,now() FROM twofactor_incomplete`);
        await due(loginJob);
        start("A", loginJob);
        await wait(loginJob, "1:completed");
        stop("A", loginJob);
        assert.equal(mails(grantor).length, 0);
        assert.equal(await sql("SELECT count(*) FROM twofactor_incomplete"), "0");
        assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "0");
    });

    await t.test("mail intents commit atomically with timeout approval", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        for (const mode of ["cut", "cut-after"]) {
            await reset();
            await seedRecovery("12345678-cccc-4ccc-8ccc-cccccccccccc", 192);
            await due(timeoutJob);
            const fault = proxy.interrupt(mode, /^COMMIT$/, { skip: 1 });
            start("A", timeoutJob, "once");
            await wait(timeoutJob, "1:retry");
            proxy.clear();
            assert.equal(fault.fired, true);
            assert.equal(await sql("SELECT status FROM emergency_access"), mode === "cut" ? "3" : "4");
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), mode === "cut" ? "0" : "2");
            assert.equal(lab.smtp.submissions.length, 0);
            await sql("UPDATE job_runs SET retry_at = clock_timestamp()");
            start("B", timeoutJob);
            await wait(timeoutJob, "2:completed");
            stop("B", timeoutJob);
            assert.equal(await sql("SELECT status FROM emergency_access"), "4");
            assert.equal(mails(grantor).length, 1);
            assert.equal(mails(grantee).length, 1);
        }
        await lab.replicaFault("A", "restart");
    });

    await t.test("lost cipher COMMIT acknowledgement preserves a cleanup intent only if rows committed", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        const cipher = "88888888-8888-4888-8888-888888888888";
        const file = join(lab.attachments, cipher, "fixture-file");
        for (const mode of ["cut", "cut-after"]) {
            await reset();
            mkdirSync(join(lab.attachments, cipher), { recursive: true });
            writeFileSync(file, "synthetic");
            await sql(`INSERT INTO ciphers (uuid, user_uuid, atype, name, data, created_at, updated_at, deleted_at)
                SELECT '${cipher}', uuid, 2, 'fixture', '{}', now(), now(), now() - interval '9 days'
                FROM users WHERE email = '${grantor}';
                INSERT INTO attachments (id, cipher_uuid, file_name, file_size)
                VALUES ('fixture-file', '${cipher}', 'fixture', 9)`);
            await due(trashJob);
            const fault = proxy.interrupt(mode, /^COMMIT$/, { skip: 1 });
            start("A", trashJob, "once");
            await wait(trashJob, "1:retry");
            proxy.clear();
            assert.equal(fault.fired, true);
            assert.equal(fault.completed, mode === "cut-after" ? "COMMIT" : undefined);
            assert.equal(await sql("SELECT count(*) FROM attachments"), mode === "cut" ? "1" : "0");
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), mode === "cut" ? "0" : "1");
            assert.ok(existsSync(file));
            await sql("UPDATE job_runs SET retry_at = clock_timestamp()");
            start("B", trashJob);
            await wait(trashJob, "2:completed");
            stop("B", trashJob);
            assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "0");
            assert.equal(existsSync(file), false);
        }
        await lab.replicaFault("A", "restart");
    });

    await t.test("cleanup keeps a restored cipher and a Send whose deletion date was extended", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        await reset();
        const cipher = "99999999-9999-4999-8999-999999999999";
        const send = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        await sql(`INSERT INTO ciphers (uuid, user_uuid, atype, name, data, created_at, updated_at, deleted_at)
            SELECT '${cipher}', uuid, 2, 'fixture', '{}', now(), now(), now() - interval '9 days'
            FROM users WHERE email = '${grantor}';
            INSERT INTO sends (uuid, user_uuid, name, atype, data, akey, access_count, creation_date, revision_date,
                deletion_date, disabled, hide_email)
            SELECT '${send}', uuid, 'fixture', 0, '{}', 'fixture', 0, now(), now(), now() - interval '1 day', false, false
            FROM users WHERE email = '${grantor}'`);
        await due(trashJob, sendJob);
        for (const [job, table, edit] of [
            [trashJob, "ciphers", "UPDATE ciphers SET deleted_at = NULL"],
            [sendJob, "sends", "UPDATE sends SET deletion_date = now() + interval '1 day'"],
        ]) {
            const held = proxy.interrupt("hold", new RegExp(`FROM (?:"${table}"|${table}\\b).*FOR UPDATE`, "s"));
            start("A", job, "once");
            await until("candidate reaches the locked recheck", () => held.fired, 8_000);
            await sql(edit);
            proxy.clear();
            await wait(job, "1:completed");
            assert.equal(await sql(`SELECT count(*) FROM ${table}`), "1");
        }
        assert.equal(await sql("SELECT count(*) FROM event"), "0");
        assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "0");
        await lab.replicaFault("A", "restart");
    });

    await t.test("a pending file intent cannot delete the bytes of a live Send", async () => {
        await reset();
        const id = "12345678-ffff-4fff-8fff-ffffffffffff";
        const dir = join(lab.data, "sends", id);
        mkdirSync(dir, { recursive: true });
        const file = join(dir, "fixture-file");
        writeFileSync(file, "synthetic");
        await sql(`INSERT INTO sends (uuid, user_uuid, name, atype, data, akey, access_count, creation_date, revision_date,
                deletion_date, disabled, hide_email)
            SELECT '${id}', uuid, 'fixture', 1, '{}', 'fixture', 0, now(), now(), now() + interval '1 day', false, false
            FROM users WHERE email = '${grantor}';
            INSERT INTO job_pending_effects(kind,subject,object,version)
            VALUES ('send-file','${id}','','1970-01-01')`);
        await due(sendJob);
        start("A", sendJob);
        await wait(sendJob, "1:completed");
        stop("A", sendJob);
        assert.ok(existsSync(file));
        assert.equal(await sql("SELECT count(*) FROM job_pending_effects"), "1");
    });

    await t.test("event cleanup advances its UUID cursor across committed batches", async (ctx) => {
        const proxy = await PostgresProxy.start(lab.db.url("A"));
        ctx.after(() => proxy.stop());
        await lab.replicaFault("A", "restart", { DATABASE_URL: proxy.url });
        await reset();
        await sql(`INSERT INTO event (uuid, event_type, event_date)
            SELECT '11111111-1111-4111-8111-' || lpad(to_hex(n), 12, '0'), 1007, now() - interval '9 days'
            FROM generate_series(1, 1500) AS series(n)`);
        await due(eventJob);
        const held = proxy.interrupt("hold", /^WITH due AS/, { skip: 1 });
        start("A", eventJob, "once");
        await until("the second event batch starts after the first commits", () => held.fired, 8_000);
        assert.equal(await sql("SELECT count(*) FROM event"), "500");
        const added = "00000000-0000-4000-8000-000000000001";
        await sql(`INSERT INTO event (uuid, event_type, event_date) VALUES ('${added}', 1007, now() - interval '9 days')`);
        proxy.clear();
        await wait(eventJob, "1:completed");
        assert.equal(await sql("SELECT uuid FROM event"), added);
        await newOccurrence(eventJob);
        start("B", eventJob, "once");
        await wait(eventJob, "1:completed");
        assert.equal(await sql("SELECT count(*) FROM event"), "0");
        await lab.replicaFault("A", "restart");
    });

    await t.test("a long event scan commits separate batches and preserves recent events", async () => {
        await reset();
        await sql(`CREATE TABLE job05_batches (tx bigint PRIMARY KEY);
            CREATE FUNCTION record_batch() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO job05_batches VALUES (txid_current()) ON CONFLICT DO NOTHING;
                IF current_setting('application_name') = 'vw-A' THEN PERFORM pg_sleep(1.7); END IF;
                RETURN NULL;
            END $$;
            CREATE TRIGGER record_batch AFTER DELETE ON event FOR EACH STATEMENT EXECUTE FUNCTION record_batch();
            INSERT INTO event (uuid, event_type, event_date)
                SELECT gen_random_uuid(), 1007, now() - interval '9 days' FROM generate_series(1, 2501);
            INSERT INTO event (uuid, event_type, event_date) VALUES (gen_random_uuid(), 1007, now())`);
        await due(eventJob);
        start("A", eventJob, "once");
        await until("the first batch has committed", async () => await sql("SELECT count(*) FROM job05_batches") === "1");
        start("B", eventJob);
        await wait(eventJob, "2:completed");
        stop("B", eventJob);
        assert.equal(await sql("SELECT count(*) FROM job05_batches"), "3");
        assert.equal(await sql("SELECT count(*) FROM event"), "1");
    });
});
