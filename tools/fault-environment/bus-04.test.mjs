import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import test from "node:test";

import { drain, event, expectStatus, quiet, sqlLiteral, startBusLab } from "./bus-lab.mjs";
import { reconcile } from "./ledger.mjs";
import { isVaultRecoveryUpdate } from "../standalone-baseline/bus-recovery-hints.mjs";

const VAULT = 17;
const other = { A: "B", B: "A" };

test("BUS-04 committed events reach the clients of both replicas", { timeout: 600_000 }, async (t) => {
    // Without mail, an invited account has accepted right away, as the standalone fixtures expect
    const { lab, client, pushEnabled, pid, withStalledNotify } = await startBusLab(t, "BUS-04", { _ENABLE_SMTP: "false", ORG_EVENTS_ENABLED: "true", ORG_GROUPS_ENABLED: "true" });
    const { Hub, PASSWORD_HASH, Recorder, encrypted, signUp, until } = client;
    const { exercise } = await import("../standalone-baseline/bus-01-scenario.mjs");
    const { exerciseCommitOrder, exerciseOverlappingGrants, refusal } = await import("../standalone-baseline/bus-04-scenario.mjs");

    const hub = (replica, device, t) => Hub.connect(t, `${lab.server(replica).url}/notifications/hub?access_token=${device.token}`);
    const note = (marker) => ({ type: 2, name: encrypted(marker), secureNote: { type: 0 } });
    // What an official client does with an update: it ignores those that name its own device
    const acts = (device, update) => update.ContextId === null || update.ContextId !== device.id;
    const relayed = () => lab.push?.submissions.filter(({ path }) => path === "/relay/push/send") ?? [];

    // The recorded frames are those of one standalone process, see expected/bus-01.wire.json: every type of update, to the
    // members with and without access, with the acting device, on the authenticated and on the anonymous hub.
    for (const origin of ["A", "B"]) {
        await t.test(`writes on ${origin} give both replicas the frames of a single node`, (t) =>
            exercise(t, lab.server(origin), undefined, { listeners: [lab.server(origin), lab.server(other[origin])], recoveryHints: true,paceWritesMs:origin==="A"?2_500:0,
                requestComparison:()=>lab.db.sql(`SELECT pg_notify('vaultwarden_bus',${sqlLiteral(JSON.stringify([2,randomUUID(),randomUUID(),{k:'g'}]))})`) }));
    }

    for (const origin of ["A", "B"]) {
        await t.test(`writes on ${origin} reach a member with overlapping grants once per connection`, (t) =>
            exerciseOverlappingGrants(t, { origin: lab.server(origin), listeners: [lab.server(origin), lab.server(other[origin])], recoveryHints: true }));
    }

    await t.test("a refused write is announced on neither replica", (t) => exerciseCommitOrder(t, {
        origin: lab.server("A"), listeners: [lab.server("A"), lab.server("B")],
        recoveryHints: true,
        async refuse(row) {
            const { create, drop } = refusal("postgresql", row);
            await lab.db.sql(create);
            return () => lab.db.sql(drop);
        },
    }));

    const enrolled = new Recorder(lab.server("A"));
    const editor = await signUp(enrolled, "editor");
    const phone = enrolled.device(editor.account, "phone");
    const tablet = enrolled.device(editor.account, "tablet");
    const editorUser = (await editor.ok("GET", "/api/accounts/profile")).id;
    const drainOrdinary = async (socket, duration) => (await drain(socket, duration))
        .filter((update) => !isVaultRecoveryUpdate(update, editorUser));
    const nextOrdinary = async (socket) => {
        const deadline = performance.now() + 15_000;
        for (;;) {
            const update = event(await socket.next(deadline - performance.now()));
            if (!isVaultRecoveryUpdate(update, editorUser)) return update;
        }
    };
    for (const device of [phone, tablet]) {
        assert.equal((await device.login(PASSWORD_HASH, "0")).status, 200);
        if (pushEnabled) await device.ok("PUT", `/api/devices/identifier/${device.id}/token`, { pushToken: `fixture-bus04-${device.name}` });
    }
    const ledger = lab.ledger("bus-04-writes");
    const write = (replica, { marker = randomUUID(), object = marker, id, device = editor } = {}) => lab.call(replica, id ? "PUT" : "POST",
        id ? `/api/ciphers/${id}` : "/api/ciphers", { token: device.token, json: note(marker) },
        { ledger, effect: { kind: "cipher", marker, object }, witness: ({ id }) => ({ id }) });
    const read = (replica, id) => lab.call(replica, "GET", `/api/ciphers/${id}`, { token: editor.token });

    await t.test("only the acting device ignores its update, whichever replica it is connected to", async (t) => {
        for (const origin of ["A", "B"]) {
            const sockets = [];
            for (const replica of ["A", "B"]) {
                for (const device of [editor, phone]) sockets.push({ device, hub: await hub(replica, device, t) });
            }
            const { id } = expectStatus(await write(origin, { device: phone }), 200);
            const received = await Promise.all(sockets.map(({ hub }) => drainOrdinary(hub)));
            for (const [index, { device }] of sockets.entries()) {
                const [update, ...extra] = received[index];
                assert.equal(update.Payload.Id, id);
                assert.equal(update.ContextId, phone.id);
                assert.equal(acts(device, update), device === editor);
                assert.deepEqual(extra, [], "one delivery per socket");
            }
        }
    });

    await t.test("each hint comes once, in order, and finds its change already readable on the other replica", async (t) => {
        const [onA, onB] = await Promise.all([hub("A", editor, t), hub("B", editor, t)]);
        const object = randomUUID();
        const { id } = expectStatus(await write("A", { marker: object }), 200);
        for (const socket of [onA, onB]) assert.equal((await nextOrdinary(socket)).Payload.Id, id);
        const revisions = [];
        for (let edit = 0; edit < 25; edit++) {
            const written = write("A", { id, object });
            const update = await nextOrdinary(onB);
            const visible = expectStatus(await read("B", id), 200);
            assert.ok(visible.revisionDate >= update.Payload.RevisionDate, "the hint came before its change");
            revisions.push(expectStatus(await written, 200).revisionDate);
            assert.equal(update.Payload.RevisionDate, revisions.at(-1));
        }
        assert.deepEqual((await drainOrdinary(onA)).map(({ Payload }) => Payload.RevisionDate), revisions);
        assert.deepEqual(await drainOrdinary(onB), []);
    });

    await t.test("one NOTIFY per event, from its origin only, with nothing but identifiers and dates", async (t) => {
        const sockets = await Promise.all(["A", "B"].map((replica) => hub(replica, editor, t)));
        // A listener of its own, which prints what it was sent once its statement ends
        const observed = lab.db.sql("BEGIN; LISTEN vaultwarden_bus; COMMIT; SELECT pg_sleep(3)", { application: "bus-observer" })
            .then((output) => Array.from(output.matchAll(/"vaultwarden_bus" with payload "(.*)" received/g), ([, payload]) => JSON.parse(payload)));
        await until("the observer listens", async () => await lab.db.sql(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'bus-observer' AND wait_event = 'PgSleep'") === "1");
        const ids = { A: [], B: [] };
        for (const replica of ["A", "B", "A", "B", "A", "A"]) ids[replica].push(expectStatus(await write(replica), 200).id);
        const events = await observed;
        assert.equal(events.length, 6, "a replica that receives an event does not publish it again");
        assert.equal(new Set(events.map(([, id]) => id)).size, 6, "every event has an identifier of its own");
        const uuid = /^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/;
        const origins = new Map();
        for (const [version, id, origin, { k: kind, d: [recipients, type, actor, payload, edges] }] of events) {
            assert.deepEqual([version, kind, type, actor, payload.k], [2, "u", 1, editor.id, "c"]);
            assert.equal(edges.length,recipients.length);
            assert.ok(edges.every((edge)=>edge===null || (edge.length===2 && edge.every(Number.isSafeInteger))));
            const [cipher, owner, organization, collections, revision] = payload.d;
            assert.deepEqual([recipients, organization, collections], [[owner], null, null]);
            for (const value of [id, origin, cipher, owner]) assert.match(value, uuid);
            assert.match(revision, /^\d{4}-\d\d-\d\dT[\d:.]+$/);
            origins.set(origin, [...origins.get(origin) ?? [], cipher]);
        }
        assert.deepEqual([...origins.values()].sort((a, b) => b.length - a.length), [ids.A, ids.B]);
        for (const socket of sockets) assert.equal((await drainOrdinary(socket)).length, 6);
        lab.event("bus-04-notify", { events: events.length, origins: origins.size });
    });

    await t.test("an event is pushed once, by the replica that made the change", { skip: !pushEnabled && "needs process-local TLS trust on Linux" }, async (t) => {
        const sockets = await Promise.all(["A", "B"].map((replica) => hub(replica, editor, t)));
        const start = relayed().length;
        const ids = [];
        for (const replica of ["A", "B", "A", "B"]) ids.push(expectStatus(await write(replica), 200).id);
        const folder = await editor.ok("POST", "/api/folders", { name: encrypted("pushed folder") });
        await editor.ok("PUT", "/api/settings/domains", { equivalentDomains: [] });
        for (const socket of sockets) assert.equal((await drainOrdinary(socket, 1_500)).length, 6);
        const pushed = relayed().slice(start).map(({ type, item }) => [type, item ?? null]);
        const expected = [...ids.map((id) => [1, id]), [7, folder.id], [10, null]];
        const sorted = (rows) => rows.map((row) => JSON.stringify(row)).sort();
        assert.deepEqual(sorted(pushed), sorted(expected), "two registered devices and two replicas still make one submission");
        lab.event("bus-04-push", { events: expected.length, submissions: pushed.length });
    });

    await t.test("a push relay that doesn't answer holds up neither the write nor its hints", { skip: !pushEnabled && "needs process-local TLS trust on Linux" }, async (t) => {
        const sockets = await Promise.all(["A", "B"].map((replica) => hub(replica, editor, t)));
        lab.serviceFault("push", "hang");
        try {
            const start = performance.now();
            const { id } = expectStatus(await write("A"), 200);
            const elapsedMs = Math.round(performance.now() - start);
            assert.ok(elapsedMs < 1_500, `the write took ${elapsedMs} ms`);
            for (const socket of sockets) assert.equal((await nextOrdinary(socket)).Payload.Id, id);
            await until("the relay was asked", () => relayed().some(({ item, mode }) => item === id && mode === "hang"));
            lab.event("bus-04-stalled-push", { acknowledgedMs: elapsedMs });
        } finally {
            lab.serviceFault("push", "ok");
        }
    });

    const failures = () => lab.server("A").log.split("notification publication failed; refresh pending").length - 1;
    // What A has logged about the hints that it could not confirm, as [since the last report, since the start]
    const reports = () => Array.from(lab.server("A").log.matchAll(/hints not confirmed: (\d+), (\d+) since startup/g),
        ([, missed, total]) => [Number(missed), Number(total)]);

    await t.test("a hint that fails is replaced by a refresh, and not sent again", async (t) => {
        const [onA, onB] = await Promise.all([hub("A", editor, t), hub("B", editor, t)]);
        const [before, reported] = [failures(), reports().length];
        let id;
        await withStalledNotify(async () => {
            ({ id } = expectStatus(await write("A"), 200));
            await until("the failure is logged", () => failures() > before, 5_000);
        });
        assert.deepEqual((await drainOrdinary(onA)).map(({ Payload }) => Payload.Id), [id]);
        const types = (await drain(onB, 4_000)).map(({ Type }) => Type);
        assert.ok(types.length && types.every((type) => type === VAULT), `B received ${types}`);
        assert.deepEqual(reports().slice(reported).map(([missed]) => missed), [1]);
    });

    await t.test("a stalled transport with a full queue fails no write, is counted, and ends in one refresh", async (t) => {
        const [onA, onB] = await Promise.all([hub("A", editor, t), hub("B", editor, t)]);
        assert.ok(await pid("A", "publish"));
        const [before, reported] = [failures(), reports().length];
        const count = 90; // More than the 64 that the publisher queues, and less than the 100 that a socket does
        const ids = [];
        let slowest = 0;
        await withStalledNotify(async () => {
            for (let batch = 0; batch < count / 3; batch++) {
                ids.push(...await Promise.all(Array.from({ length: 3 }, async () => {
                    const start = performance.now();
                    const { id } = expectStatus(await write("A"), 200);
                    slowest = Math.max(slowest, performance.now() - start);
                    return id;
                })));
            }
            await until("the failure is logged", () => failures() > before, 5_000);
        });
        assert.ok(slowest < 1_500, `the slowest write took ${Math.round(slowest)} ms`);
        const local = (await drainOrdinary(onA)).map(({ Payload }) => Payload.Id);
        assert.deepEqual(local.toSorted(), ids.toSorted(), "the clients of A got every hint");
        const remote = await drain(onB, 4_000);
        assert.ok(remote.some(({ Type }) => Type === VAULT), "the clients of B are told to sync");
        const hinted = remote.filter(({ Type }) => Type !== VAULT).map(({ Payload }) => Payload.Id);
        assert.equal(new Set(hinted).size, hinted.length, "what was queued is not sent twice");
        const lost = reports().slice(reported).reduce((sum, [missed]) => sum + missed, 0);
        assert.equal(lost, count - hinted.length, "every hint that B did not get is counted, and reported once");
        assert.equal(reports().at(-1)[1], reports().reduce((sum, [missed]) => sum + missed, 0), "the total adds up");
        const { ciphers } = expectStatus(await lab.call("B", "GET", "/api/sync?excludeDomains=true", { token: editor.token }), 200);
        assert.ok(ids.every((id) => ciphers.some((cipher) => cipher.id === id)), "the sync on B has every write");
        lab.event("bus-04-stalled-transport", { writes: count, slowestMs: Math.round(slowest), lost, hinted: hinted.length });
        await drain(onA);
        const { id } = expectStatus(await write("A"), 200);
        for (const socket of [onA, onB]) assert.equal((await nextOrdinary(socket)).Payload.Id, id, "forwarding goes on");
    });

    lab.seal(ledger);
    const report = await reconcile(ledger.path, async ({ marker }, witness) => {
        const id = await lab.db.sql(`SELECT uuid FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}`);
        if (!id) return "absent";
        return id === witness.id ? "present" : "partial";
    });
    const unexpected = report.results.filter(({ classification }) =>
        !["acknowledged-and-present", "acknowledged-superseded"].includes(classification));
    assert.deepEqual(unexpected, []);
});
