import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { promisify } from "node:util";

import { reconcile } from "./ledger.mjs";

const exec = promisify(execFile);
const contract = "api::notifications::tests::postgres_bus_satisfies_publish_contract";
const writerProbe = "api::notifications::postgres::tests::postgres_bus_writer_probe_rejects_read_only";
const drainProbe = "api::notifications::postgres::tests::postgres_bus_shutdown_drains_healthy_publications";
const replica = "api::notifications::postgres::tests::postgres_bus_lab_replica";
const sqlLiteral = (value) => `'${value.replaceAll("'", "''")}'`;
const shellArg = (value) => `'${value.replaceAll("'", "'\\''")}'`;
const event = (frame) => frame[4]?.[0];
const cipher = (id) => (frame) => event(frame)?.Payload?.Id === id;
const refresh = (frame) => event(frame)?.Type === 5;

function expectStatus(answer, status) {
    assert.equal(answer.status, status);
    return answer.body;
}

async function quiet(hub, duration = 500) {
    const deadline = performance.now() + duration;
    while (performance.now() < deadline) {
        try {
            const frame = await hub.next(deadline - performance.now());
            assert.equal(frame[0], 6, "unexpected delivery during quiet window");
        } catch (error) {
            if (error.message !== "Timed out waiting until the hub sends a message") throw error;
            break;
        }
    }
}

async function nextEvent(hub, until) {
    let match;
    await until("the hub receives an update", async () => {
        if (!hub.hasPendingFrame) return false;
        const frame = await hub.next();
        if (frame[0] !== 6) match = frame;
        return match;
    }, 5_000);
    return match;
}

test("BUS-03 PostgreSQL transport on two replicas", { timeout: 180_000 }, async (t) => {
    assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL-feature vaultwarden test binary");
    const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
    const scratch = mkdtempSync(join(tmpdir(), "vw-bus03-"));
    const wrapper = join(scratch, "vaultwarden");
    writeFileSync(wrapper, `#!/bin/sh\nexec ${shellArg(bin)} --exact ${replica} --ignored --nocapture\n`, { mode: 0o700 });
    process.env.VW_BASELINE_BIN = wrapper;
    const { Lab } = await import("./lab.mjs");
    const { Hub, PASSWORD_HASH, Recorder, encrypted, signUp, until, upgradeStatus } = await import("../standalone-baseline/lib.mjs");
    const lab = new Lab();
    let interrupted = false;
    const interrupt = (code) => {
        if (interrupted) return;
        interrupted = true;
        void lab.close().then(() => process.exit(code), () => process.exit(1));
    };
    const sigint = () => interrupt(130);
    const sigterm = () => interrupt(143);
    process.on("SIGINT", sigint);
    process.on("SIGTERM", sigterm);
    process.once("exit", (code) => {
        rmSync(scratch, { recursive: true, force: true });
        if (!code && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        else process.stderr.write(`BUS-03 evidence at ${lab.evidence}\n`);
    });
    t.after(async () => {
        try { await lab.close(); }
        finally {
            process.off("SIGINT", sigint);
            process.off("SIGTERM", sigterm);
        }
    });
    await lab.start();
    const pushEnabled = lab.pushEnabled ?? (process.platform === "linux");

    await t.test("publish contract, writer probe and graceful drain through real PostgreSQL", async () => {
        const writer = new URL(lab.db.url("contract"));
        writer.searchParams.set("sslmode", "disable");
        const passwordFile = join(scratch, "pgpass");
        writeFileSync(passwordFile, `${writer.hostname}:${writer.port}:${writer.pathname.slice(1)}:${writer.username}:${writer.password}\n`, { mode: 0o600 });
        for (const name of [contract, writerProbe, drainProbe]) {
            const { stdout } = await exec(bin, ["--ignored", "--exact", name], {
                timeout: 20_000, env: { ...process.env, PGPASSFILE: passwordFile, VW_BUS03_TEST_DATABASE_URL: writer.href },
            });
            assert.match(stdout, /1 passed; 0 failed/);
        }
    });
    await t.test("PostgreSQL accepts 7999 encoded bytes and rejects 8000 and 8001", async () => {
        await lab.db.sql("SELECT pg_catalog.pg_notify('vw_bus_limit_test', repeat('x', 7999))");
        for (const size of [8000, 8001]) {
            await lab.db.sql(`DO $$ BEGIN
                PERFORM pg_catalog.pg_notify('vw_bus_limit_test', repeat('x', ${size}));
                RAISE EXCEPTION 'oversize NOTIFY unexpectedly accepted';
            EXCEPTION WHEN invalid_parameter_value THEN NULL; END $$`);
        }
    });

    const enrollment = lab.ledger("bus-03-enrollment");
    class Enrollment extends Recorder {
        call(actor, method, path, options) {
            const writerProbe = "api::notifications::postgres::tests::postgres_bus_writer_probe_rejects_read_only";
const replica = this.server === lab.server("A") ? "A" : "B";
            return lab.call(replica, method, path, options, { ledger: enrollment, effect: { kind: path, actor } });
        }
    }
    const editor = await signUp(new Enrollment(lab.server("A")), "bus-editor");
    if (pushEnabled) {
        const mobile = new Enrollment(lab.server("B")).device(editor.account, "mobile");
        mobile.token = expectStatus(await mobile.tokenRequest({
            grant_type: "password", username: editor.account.email, password: PASSWORD_HASH, scope: "api offline_access",
            client_id: "mobile", deviceType: "0", deviceIdentifier: mobile.id, deviceName: mobile.name,
        }), 200).access_token;
        await mobile.ok("PUT", `/api/devices/identifier/${mobile.id}/token`, { pushToken: "fixture-bus03-push-token" });
    }
    lab.seal(enrollment);
    const auth = { token: editor.token };
    const hub = (replica, ctx) => Hub.connect(ctx, `${lab.server(replica).url}/notifications/hub?access_token=${editor.token}`);
    const ledger = lab.ledger("bus-03-writes");
    const write = (replica, { path = "/api/ciphers", org, collections, marker = randomUUID() } = {}) => {
        const note = { type: 2, organizationId: org, name: encrypted(marker), secureNote: { type: 0 } };
        return lab.call(replica, "POST", path, { ...auth, json: org ? { cipher: note, collectionIds: collections } : note }, {
            ledger, effect: { kind: "cipher", marker, object: marker }, witness: ({ id }) => ({ id }),
        });
    };
    const pid = async (replica, role) => {
        const rows = await lab.db.sql(`SELECT pid FROM pg_stat_activity WHERE application_name = 'vw-${replica}-bus-${role}'`);
        if (!rows) return undefined;
        assert.match(rows, /^\d+$/, `one dedicated ${role} session on ${replica}`);
        return Number(rows);
    };
    const account = expectStatus(await lab.call("B", "GET", "/api/accounts/profile", auth), 200);
    const pushCount = (id) => lab.push?.submissions.filter(({ path, item }) => path === "/relay/push/send" && item === id).length ?? 0;

    await t.test("a committed A write reaches B and its origin once; the Linux fixture records one push", async (ctx) => {
        const [onA, onB] = await Promise.all([hub("A", ctx), hub("B", ctx)]);
        assert.ok(await pid("A", "listen"));
        assert.ok(await pid("B", "listen"));
        assert.equal(await pid("A", "publish"), undefined, "publisher connects on first event");
        const item = expectStatus(await write("A"), 200);
        for (const socket of [onA, onB]) {
            const frame = await nextEvent(socket, until);
            assert.ok(cipher(item.id)(frame));
            assert.equal(event(frame).ContextId, editor.id);
        }
        assert.notEqual(await pid("A", "publish"), await pid("A", "listen"));
        expectStatus(await lab.call("B", "GET", `/api/ciphers/${item.id}`, auth), 200);
        await quiet(onA);
        assert.equal(pushCount(item.id), Number(pushEnabled));
        lab.event("bus-03-cross-replica", { originFrames: 1, peerFrames: 1, pushSubmissions: Number(pushEnabled) });
    });

    const orgLedger = lab.ledger("bus-03-organization");
    const organization = expectStatus(await lab.call("A", "POST", "/api/organizations", {
        ...auth, json: { name: "BUS test organization", billingEmail: editor.account.email, collectionName: encrypted("collection"),
            key: encrypted("organization key"), planType: 0 },
    }, { ledger: orgLedger, effect: { kind: "organization" } }), 200);
    lab.seal(orgLedger);

    await t.test("oversize committed event requests a vault refresh on B", async (ctx) => {
        const collections = (await lab.db.sql(`INSERT INTO collections (uuid, org_uuid, name)
            SELECT gen_random_uuid()::text, ${sqlLiteral(organization.id)}, ${sqlLiteral(encrypted("collection"))}
            FROM generate_series(1, 220) RETURNING uuid`)).split("\n");
        assert.equal(collections.length, 220);
        const [onA, onB] = await Promise.all([hub("A", ctx), hub("B", ctx)]);
        const item = expectStatus(await write("A", { path: "/api/ciphers/create", org: organization.id, collections }), 200);
        assert.ok(cipher(item.id)(await nextEvent(onA, until)));
        const remote = await nextEvent(onB, until);
        assert.ok(refresh(remote), "B receives SyncVault rather than a partial cipher event");
        assert.deepEqual(Object.keys(event(remote).Payload).sort(), ["Date", "UserId"]);
        assert.equal(event(remote).Payload.UserId, account.id);
        expectStatus(await lab.call("B", "GET", `/api/ciphers/${item.id}`, auth), 200);
        await quiet(onA);
        lab.event("bus-03-oversize", { collections: collections.length, refresh: true });
    });

    await t.test("rollback of a shared cipher emits no event", async (ctx) => {
        const marker = randomUUID();
        await lab.db.sql(`CREATE FUNCTION bus_test_rollback() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN IF NEW.name = ${sqlLiteral(encrypted(marker))} THEN RAISE EXCEPTION 'test commit failure'; END IF;
            RETURN NEW; END $$;
            CREATE CONSTRAINT TRIGGER bus_test_rollback AFTER INSERT OR UPDATE ON ciphers DEFERRABLE INITIALLY DEFERRED
            FOR EACH ROW EXECUTE FUNCTION bus_test_rollback()`);
        const [onA, onB] = await Promise.all([hub("A", ctx), hub("B", ctx)]);
        try {
            const collections = expectStatus(await lab.call("A", "GET", `/api/organizations/${organization.id}/collections`, auth), 200);
            const answer = await write("A", { path: "/api/ciphers/create", org: organization.id, collections: [collections.data[0].id], marker });
            assert.equal(answer.outcome, "rejected");
            assert.equal(await lab.db.sql(`SELECT count(*) FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}`), "0");
            const committed = expectStatus(await write("A"), 200);
            for (const socket of [onA, onB]) {
                assert.ok(cipher(committed.id)(await nextEvent(socket, until)), "the next frame is the committed control");
            }
            await Promise.all([quiet(onA), quiet(onB)]);
        } finally {
            await lab.db.sql("DROP TRIGGER bus_test_rollback ON ciphers; DROP FUNCTION bus_test_rollback()");
        }
    });

    await t.test("B reconnects on a fresh listener and refreshes before receiving new hints", async (ctx) => {
        const onB = await hub("B", ctx);
        const request = randomUUID();
        const anonymous = await Hub.connect(ctx, `${lab.server("B").url}/notifications/anonymous-hub?token=${request}`);
        const before = await pid("B", "listen");
        assert.ok(before);
        assert.equal(await lab.db.sql(`SELECT pg_terminate_backend(${before})`), "t");
        await until("a replacement listener on B", async () => {
            const after = await pid("B", "listen");
            return after && after !== before;
        });
        assert.ok(refresh(await nextEvent(onB, until)), "a missed interval requests refresh even with no following writes");
        const approval = JSON.stringify([1, randomUUID(), randomUUID(), { k: "a", d: [account.id, request] }]);
        await lab.db.sql(`SELECT pg_catalog.pg_notify('vaultwarden_bus', ${sqlLiteral(approval)})`);
        assert.equal(event(await nextEvent(anonymous, until)).Payload.Id, request, "pending approval socket survived reconnect");
        const item = expectStatus(await write("A"), 200);
        assert.ok(cipher(item.id)(await nextEvent(onB, until)));
        lab.event("bus-03-reconnect", { refreshed: true });
    });

    await t.test("closing an idle publisher is quiet and the next write reaches B", async (ctx) => {
        const onB = await hub("B", ctx);
        const publisher = await pid("A", "publish");
        assert.ok(publisher);
        assert.equal(await lab.db.sql(`SELECT pg_terminate_backend(${publisher})`), "t");
        await quiet(onB, 1_500);
        assert.equal(await pid("A", "publish"), undefined);
        const item = expectStatus(await write("A"), 200);
        assert.ok(cipher(item.id)(await nextEvent(onB, until)));
    });

    await t.test("a stalled NOTIFY session does not hold the write or local hint", async (ctx) => {
        const [onA, onB] = await Promise.all([hub("A", ctx), hub("B", ctx)]);
        const stalled = await pid("A", "publish");
        assert.ok(stalled);
        const definition = await lab.db.sql("SELECT pg_get_functiondef('pg_catalog.pg_notify(text,text)'::regprocedure)");
        // Only the publisher's statement is delayed. The request pool and listener can still use the writer.
        await lab.db.sql(`CREATE OR REPLACE FUNCTION pg_catalog.pg_notify(text, text)
            RETURNS void LANGUAGE SQL VOLATILE AS $$ SELECT pg_sleep(10) $$`);
        try {
            const start = performance.now();
            const item = expectStatus(await write("A"), 200);
            const elapsedMs = Math.round(performance.now() - start);
            assert.ok(elapsedMs < 1500, `acknowledgement took ${elapsedMs} ms while NOTIFY was stalled`);
            assert.ok(cipher(item.id)(await nextEvent(onA, until)));
            expectStatus(await lab.call("B", "GET", `/api/ciphers/${item.id}`, auth), 200);
            await until("the publisher deadline expires", () => lab.server("A").log.includes("notification publication failed; refresh pending"), 5_000);
            lab.event("bus-03-stalled-notify", { acknowledgedMs: elapsedMs });
        } finally {
            await lab.db.sql(definition);
            await lab.db.sql(`SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid = ${stalled}`);
        }
        assert.ok(refresh(await nextEvent(onB, until)), "a failed publication signals a gap to peers");
    });

    await t.test("a stalled listener is detected, shutdown stays bounded, and B refreshes after recovery", async (ctx) => {
        const onB = await hub("B", ctx);
        const marker = "PostgreSQL notification subscription lost";
        const priorLosses = lab.server("B").log.split(marker).length;
        await lab.db.pause();
        try {
            await until("B detects the stalled listener", () => lab.server("B").log
                .split(marker).length > priorLosses, 10_000);
            const start = performance.now();
            const exit = await lab.replicaFault("A", "stop");
            const elapsedMs = Math.round(performance.now() - start);
            assert.equal(exit.exitCode, 0);
            assert.equal(exit.signal, null);
            assert.ok(elapsedMs < 5_000, `shutdown took ${elapsedMs} ms with PostgreSQL paused`);
            lab.event("bus-03-stopped-listener-shutdown", { elapsedMs });
        } finally {
            await lab.db.resume();
        }
        assert.ok(refresh(await nextEvent(onB, until)), "B refreshes after recovering its subscription");
        await until("A's old bus sessions are gone", async () =>
            (await pid("A", "listen")) === undefined && (await pid("A", "publish")) === undefined);
    });

    await t.test("disabled origin skips NOTIFY and the Linux fixture still records push", async (ctx) => {
        await lab.replicaFault("A", "restart", { ENABLE_WEBSOCKET: "false" });
        assert.equal(await upgradeStatus(`${lab.server("A").url}/notifications/hub?access_token=${editor.token}`), 404);
        const onB = await hub("B", ctx);
        const item = expectStatus(await write("A"), 200);
        assert.equal(pushCount(item.id), Number(pushEnabled));
        await quiet(onB);
        assert.equal(await pid("A", "publish"), undefined, "the disabled origin has not published");
        lab.event("bus-03-disabled-websocket", { pushed: pushEnabled, published: false });
    });

    lab.seal(ledger);
    const report = await reconcile(ledger.path, async ({ marker }, witness) => {
        const id = await lab.db.sql(`SELECT uuid FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}`);
        if (!id) return "absent";
        return id === witness.id ? "present" : "partial";
    });
    assert.equal(report.results.filter(({ classification }) => classification === "rejected-and-absent").length, 1);
    assert.ok(report.results.every(({ classification }) => ["acknowledged-and-present", "rejected-and-absent"].includes(classification)));
});
