import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { rmSync } from "node:fs";
import { test } from "node:test";
import { Recorder, encrypted, signUp, until } from "../standalone-baseline/lib.mjs";
import { applyClientResponse, expectUnavailable } from "../standalone-baseline/iam04-client.mjs";
import { Lab } from "./lab.mjs";

test("IAM-04 guard and refresh retain a usable client cache across a database fault", { timeout: 100_000 }, async (t) => {
    const lab = new Lab();
    t.after(async () => {
        await lab.close();
        if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    });
    await lab.start();

    const a = new Recorder(lab.server("A"));
    const b = new Recorder(lab.server("B"));
    const device = await signUp(a, "iam04");
    const saved = await device.ok("POST", "/api/ciphers", {
        type: 2, name: encrypted("cached item"), secureNote: { type: 0 },
    });
    const sync = (replica, token = device.token) => replica.call("cache", "GET", "/api/sync", { token });
    const refresh = (replica, refresh_token = device.refreshToken) => replica.call("cache", "POST", "/identity/connect/token", {
        form: { grant_type: "refresh_token", client_id: "web", refresh_token },
    });

    const initial = await sync(b);
    assert.equal(initial.status, 200);
    assert.equal(initial.body.ciphers.find(({ id }) => id === saved.id)?.name, saved.name);
    const original = { access: device.token, refresh: device.refreshToken, cache: initial.body.ciphers };
    const clients = ["javascript", "android", "ios"].map((cohort) => [cohort, { ...original }]);

    // Check the authoritative device row without putting its token or contents into the evidence.
    assert.match(device.id, /^[a-f0-9-]+$/i);
    const deviceFingerprint = async () => {
        const rows = await lab.db.sql(`SELECT json_agg(devices) FROM devices WHERE uuid = '${device.id}'`);
        assert.equal(JSON.parse(rows).length, 1);
        return createHash("sha256").update(rows).digest("hex");
    };
    const before = await deviceFingerprint();

    // Pin both queries after pool checkout. Pause alone also pauses the database's
    // timeout machinery, so resume the database before severing the blocked sessions.
    const blocker = lab.db.sql("BEGIN; LOCK TABLE devices IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(60)",
        { application: "iam04-blocker", timeout: 25_000 }).catch((err) => err);
    let pending = [];
    try {
        await until("database fixture holds the devices lock", async () => Number(await lab.db.sql(
            "SELECT count(*) FROM pg_locks WHERE relation = 'devices'::regclass AND mode = 'AccessExclusiveLock' AND granted",
        )) === 1, 10_000);
        pending = [sync(a), refresh(b)];
        const results = Promise.allSettled(pending);
        await until("both authenticated queries reached the database", async () => Number(await lab.db.sql(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B') AND wait_event_type = 'Lock'",
        )) >= 2, 10_000);
        await lab.db.pause();
        try {
            const observation = await Promise.race([
                results.then(() => "replied"),
                new Promise((resolve) => setTimeout(() => resolve("pending"), 150)),
            ]);
            assert.equal(observation, "pending");
        } finally {
            await lab.db.resume();
        }
        assert.ok(await lab.db.terminateSessions() >= 2);
        const [failedSync, failedRefresh] = await Promise.all(pending);
        expectUnavailable(failedSync, "sync with terminated database session on A");
        expectUnavailable(failedRefresh, "refresh with terminated database session on B");
        for (const [cohort, state] of clients) {
            applyClientResponse(cohort, state, "sync", failedSync);
            applyClientResponse(cohort, state, "refresh", failedRefresh);
            assert.deepEqual(state, original);
        }
        lab.event("iam04-query-failures", { sync: failedSync.status, refresh: failedRefresh.status, retainedCache: true });
    } finally {
        await lab.db.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'iam04-blocker'");
        await blocker;
        await Promise.allSettled(pending);
    }
    assert.equal(await deviceFingerprint(), before, "no device recreation, touch or token change on lookup error");

    await lab.db.stop();
    try {
        const [failedSync, failedRefresh] = await Promise.all([sync(b), refresh(a)]);
        expectUnavailable(failedSync, "sync without a database connection on B");
        expectUnavailable(failedRefresh, "refresh without a database connection on A");
        for (const [cohort, state] of clients) {
            applyClientResponse(cohort, state, "sync", failedSync);
            applyClientResponse(cohort, state, "refresh", failedRefresh);
            assert.deepEqual(state, original);
        }
        lab.event("iam04-pool-failures", { sync: failedSync.status, refresh: failedRefresh.status, retainedCache: true });
    } finally {
        await lab.db.restart();
    }
    assert.equal(await deviceFingerprint(), before);
    const resumed = await refresh(a, original.refresh);
    assert.equal(resumed.status, 200);
    const caughtUp = await sync(b, resumed.body.access_token);
    assert.equal(caughtUp.status, 200);
    for (const [cohort, state] of clients) {
        applyClientResponse(cohort, state, "refresh", resumed);
        applyClientResponse(cohort, state, "sync", caughtUp);
        assert.deepEqual(state.cache, original.cache);
    }

    const rejected = await refresh(b, "invalid-refresh-token");
    assert.equal(rejected.status, 400);
    assert.deepEqual(rejected.body, { error: "invalid_grant" });
    for (const [cohort, state] of clients) {
        applyClientResponse(cohort, state, "refresh", rejected);
        assert.equal(state.access, undefined);
        assert.equal(state.refresh, undefined);
        if (cohort !== "ios") assert.equal(state.cache, undefined);
    }
    lab.event("iam04-recovery", { sync: caughtUp.status, refresh: resumed.status, rejection: rejected.status });
});

test("IAM-04 login on a checked-out connection lost during PostgreSQL restart is retryable", { timeout: 100_000 }, async (t) => {
    const { Mailbox } = await import("../standalone-baseline/authenticators.mjs");
    const mailbox = await Mailbox.open();
    const lab = new Lab({ ...mailbox.env, REQUIRE_DEVICE_EMAIL: "true", SMTP_TIMEOUT: "30" });
    t.after(async () => {
        await lab.close();
        mailbox.close();
        if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    });
    await lab.start();
    const recorder = new Recorder(lab.server("A"));
    const alice = await signUp(recorder, "dead-connection");
    const device = recorder.device(alice.account, "restart-during-required-mail");
    const hold = mailbox.holdDelivery();
    const pending = device.login();
    const deviceFingerprint = async () => createHash("sha256").update(
        await lab.db.sql(`SELECT json_agg(devices) FROM devices WHERE uuid = '${device.id}'`),
    ).digest("hex");
    let before;
    // Observe SMTP only after the handler has checked out and used its SQL connection.
    // Keep that same connection across a complete restart, then let the final save run.
    try {
        await Promise.race([hold.arrived, pending.then(() => assert.fail("login returned before the SMTP barrier"))]);
        before = await deviceFingerprint();
        await lab.db.stop();
        await lab.db.restart();
    } finally {
        hold.release();
    }
    const failed = await pending;
    expectUnavailable(failed, "final device save on the pre-restart connection");
    assert.equal(await deviceFingerprint(), before, "the failed final save leaves the device row unchanged");
    assert.equal((await device.login()).status, 200, "the same valid input succeeds after recovery");
    assert.equal((await device.ok("GET", "/api/sync")).profile.email, alice.account.email);
    lab.event("iam04-dead-connection-recovery", { failed: failed.status, recovered: 200 });
});
