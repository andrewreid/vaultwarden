// How many round trips to PostgreSQL a request makes, one after the other, for the cohorts and operation classes of
// docs/ha/FND-02-service-objectives.md. Each statement is in expected/round-trips.*.json, in order. What they mean is in
// docs/ha/DB-01-consistency-boundaries.md.

import assert from "node:assert/strict";
import { before, describe, test } from "node:test";

import { encrypted, matchesExpected, signUp } from "./lib.mjs";
import {
    collectionsOf, createOrganization, fileContent, fileSendData, importData, invite, join, login, many, migrate,
    needsPostgres, sendData, startThroughProxy, sync,
} from "./through-proxy.mjs";

// With one connection, which statements it has prepared before doesn't depend on which connection a request gets.
async function start(t, env) {
    const pool = { DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "1" };
    const service = await startThroughProxy({ ...pool, ORG_GROUPS_ENABLED: "true", ...env });
    t.after(service.stop);
    return service;
}

const importItems = (device, count) => device.ok("POST", "/api/ciphers/import", importData(count));

// An organization with `ciphers` items, spread over its `collections` collections but the first
async function filledOrganization(owner, collections, ciphers) {
    const { id } = await createOrganization(owner);
    await owner.ok("POST", `/api/ciphers/import-organization?organizationId=${id}`, {
        ciphers: many(ciphers, (i) => login(`shared item ${i}`, { organizationId: id })),
        collections: many(collections - 1, (i) => ({ name: encrypted(`collection ${i + 1}`) })),
        collectionRelationships: many(ciphers, (i) => ({ key: i, value: i % (collections - 1) })),
    });
    const ids = await collectionsOf(owner, id);
    assert.equal(ids.length, collections);
    return { id, collections: ids };
}

// Runs `action` until the connection has prepared its statements, and returns the round trips of the next time.
// Statements that Diesel never caches still show as prepared.
async function warm(proxy, action) {
    await action();
    return summarize(await proxy.record(action));
}

// `statements` counts protocol execute messages. PostgreSQL BEGIN and SET LOCAL share one such message.
// `commits` are the statements that could have to wait for a standby: the commit of a transaction, and each write outside
// of one. `waits` are those of them that changed a row, going by what PostgreSQL answered. Only these do wait.
function summarize(trips) {
    const count = (kind) => trips.filter((trip) => trip.kind === kind).length;
    const statements = [];
    let [commits, waits] = [0, 0];
    let transaction = false;
    let changes = false;
    for (const { kind, summary, result } of trips) {
        if (kind === "ping") statements.push("-- a connection from the pool");
        if (kind !== "execute") continue;
        statements.push(summary);
        if (summary === "BEGIN") [transaction, changes] = [true, false];
        if (/^(INSERT|UPDATE|DELETE)/.test(result) && !result.endsWith(" 0")) changes = true;
        if (summary === "COMMIT") transaction = false;
        if (!transaction && /^(INSERT|UPDATE|DELETE|COMMIT)/.test(summary)) {
            commits++;
            if (changes) waits++;
            changes = false;
        }
    }
    return {
        roundTrips: trips.length,
        statements: count("execute"),
        pings: count("ping"),
        prepared: count("prepare"),
        commits,
        waits,
        sequence: folded(statements),
    };
}

// Repeats of up to twenty statements as one, so that it shows what is done per item
function folded(list) {
    const result = [];
    for (let i = 0; i < list.length; ) {
        let best = { size: 1, times: 1 };
        for (let size = 1; size <= 20; size++) {
            let times = 1;
            const same = (n) => list.slice(i, i + size).every((entry, k) => entry === list[i + n * size + k]);
            while (same(times)) times++;
            if (times > 1 && size * times > best.size * best.times) best = { size, times };
        }
        const part = list.slice(i, i + best.size);
        result.push(best.times > 1 ? `${best.times} x (${part.join(", ")})` : part[0]);
        i += best.size * best.times;
    }
    return result;
}

// Each has a server of its own, so they can run at the same time.
describe("round trips", { ...needsPostgres, concurrency: true }, () => {
    before(migrate);

    test("of a sync", async (t) => {
        const { proxy, recorder } = await start(t);
        const counts = {};
        const syncs = (device) => () => sync(device);
        const alice = await signUp(recorder, "alice");
        counts["sync, no items"] = await warm(proxy, syncs(alice));
        await importItems(alice, 300);
        counts["sync, S-personal"] = await warm(proxy, syncs(alice));

        const bob = await signUp(recorder, "bob");
        await importItems(bob, 100);
        for (const name of ["sync, one organization", "sync, S-org"]) {
            const org = await filledOrganization(alice, 10, 100);
            await join(alice, org.id, org.collections, [bob]);
            counts[name] = await warm(proxy, syncs(bob));
        }

        const withoutGroups = await start(t, { ORG_GROUPS_ENABLED: "false" });
        withoutGroups.recorder.suffix = recorder.suffix;
        const again = withoutGroups.recorder.device(bob.account, "without groups");
        await again.login();
        counts["sync, S-org, without groups"] = await warm(withoutGroups.proxy, syncs(again));
        matchesExpected(t, "round-trips.sync", counts);
    });

    test("of a sync by a member of a large organization", async (t) => {
        const { proxy, recorder } = await start(t);
        const counts = {};
        const carol = await signUp(recorder, "carol");
        const dave = await signUp(recorder, "dave");
        // A tenth of the cohort, which takes minutes to fill. It makes as many round trips, see the document.
        const large = await filledOrganization(carol, 10, 200);
        await join(carol, large.id, large.collections, [dave]);
        const invited = many(48, (i) => `member-${i}-${recorder.suffix}@baseline.example`);
        await invite(carol, large.id, large.collections.slice(0, 1), invited);
        counts["sync, S-large at a tenth"] = await warm(proxy, () => sync(dave));
        counts["sync, S-large at a tenth, as the owner"] = await warm(proxy, () => sync(carol));
        matchesExpected(t, "round-trips.sync-large", counts);
    });

    test("of the first sync on a new connection", async (t) => {
        const { proxy, recorder, restart } = await start(t);
        const counts = {};
        const alice = await signUp(recorder, "alice");
        const first = async () => summarize(await proxy.record(() => sync(alice)));
        await restart();
        counts["sync, no items, first request after a restart"] = await first();
        await restart();
        await alice.login();
        counts["sync, no items, after a restart and a login"] = await first();
        matchesExpected(t, "round-trips.cold", counts);
    });

    test("of a session, an edit and an import", async (t) => {
        const { proxy, recorder } = await start(t);
        const counts = {};
        const alice = await signUp(recorder, "alice");
        counts["light read"] = await warm(proxy, () => alice.ok("GET", "/api/accounts/revision-date"));
        counts["login, known device"] = await warm(proxy, () => alice.login());
        counts["login, new device"] = await warm(proxy, () => recorder.device(alice.account, "new").login());
        counts["refresh"] = await warm(proxy, () => alice.refresh());

        const own = await alice.ok("POST", "/api/ciphers", login("own"));
        counts["create"] = await warm(proxy, () => alice.ok("POST", "/api/ciphers", login("another")));
        const edit = (extra) => alice.ok("PUT", `/api/ciphers/${own.id}`, login("edited", extra));
        counts["edit"] = await warm(proxy, () => edit());
        const folders = [];
        for (const name of ["a", "b"]) folders.push(await alice.ok("POST", "/api/folders", { name: encrypted(name) }));
        await edit({ folderId: folders[0].id, favorite: true });
        // Every time to the other folder, and to the other state
        let moves = 0;
        counts["edit, with another folder and a favorite"] = await warm(proxy, () => {
            moves++;
            return edit({ folderId: folders[moves % 2].id, favorite: moves % 2 === 0 });
        });

        for (const count of [1, 10, 100]) {
            counts[`import of ${count} items`] = await warm(proxy, () => importItems(alice, count));
        }
        matchesExpected(t, "round-trips.vault", counts);
    });

    test("of an edit of a shared item", async (t) => {
        const { proxy, recorder } = await start(t);
        const counts = {};
        const [carol, ...members] = await Promise.all(many(11, (i) => signUp(recorder, `member-${i}`)));
        // Members that are only invited don't count: an edit writes to each confirmed member that has access
        const shared = await filledOrganization(carol, 2, 1);
        const { data } = await carol.ok("GET", `/api/ciphers/organization-details?organizationId=${shared.id}`);
        const editShared = () => carol.ok("PUT", `/api/ciphers/${data[0].id}`, login("edited", { organizationId: shared.id }));
        const [dave] = await join(carol, shared.id, shared.collections, [members.pop()]);
        counts["edit, shared with 2 members"] = await warm(proxy, editShared);
        // Overlapping direct and group grants must leave the revision write at one statement.
        const group = await carol.ok("POST", `/api/organizations/${shared.id}/groups`, {
            ...{ name: "Synthetic group", externalId: null, users: [dave] },
            collections: shared.collections.map((id) => ({ id, readOnly: false, hidePasswords: false, manage: false })),
        });
        counts["edit, shared with 2 members, one also through a group"] = await warm(proxy, editShared);
        await carol.ok("DELETE", `/api/organizations/${shared.id}/groups/${group.id}`);
        await join(carol, shared.id, shared.collections, members);
        counts["edit, shared with 11 members"] = await warm(proxy, editShared);
        matchesExpected(t, "round-trips.shared", counts);
    });

    test("of folder create, trash and Send delete", async (t) => {
        const { proxy, recorder } = await start(t);
        const owner = await signUp(recorder, "revision-boundaries");
        const counts = {};
        counts["folder create"] = await warm(proxy, () => owner.ok("POST", "/api/folders", { name: encrypted("folder") }));
        for (const [name, create, method, path] of [
            ["trash cipher", () => owner.ok("POST", "/api/ciphers", login("trash")), "PUT", (id) => `/api/ciphers/${id}/delete`],
            ["delete text Send", () => owner.ok("POST", "/api/sends", sendData(recorder)), "DELETE", (id) => `/api/sends/${id}`],
        ]) {
            const first = await create();
            await owner.ok(method, path(first.id));
            const second = await create();
            counts[name] = summarize(await proxy.record(() => owner.ok(method, path(second.id))));
        }
        matchesExpected(t, "round-trips.revisions", counts);
    });

    test("of a file", async (t) => {
        const { proxy, recorder } = await start(t);
        const counts = {};
        const alice = await signUp(recorder, "alice");
        const own = await alice.ok("POST", "/api/ciphers", login("own"));
        const reservation = { key: encrypted("key"), fileName: encrypted("file"), fileSize: fileContent.length };
        let reserved;
        counts["attachment, reserve"] = await warm(proxy, async () => {
            reserved = await alice.ok("POST", `/api/ciphers/${own.id}/attachment/v2`, reservation);
        });
        counts["attachment, upload"] = await warm(proxy, async () =>
            assert.equal((await alice.upload(`/api${reserved.url}`, "file", fileContent)).status, 200),
        );
        let granted;
        counts["attachment, grant"] = await warm(proxy, async () => {
            granted = await alice.ok("GET", `/api/ciphers/${own.id}/attachment/${reserved.attachmentId}`);
        });
        counts["attachment, application-served download"] = await warm(proxy, async () =>
            assert.equal((await recorder.call("anyone", "GET", granted.url)).body, fileContent),
        );

        const files = [];
        counts["file Send, reserve"] = await warm(proxy, async () =>
            files.push(await alice.ok("POST", "/api/sends/file/v2", fileSendData(recorder))),
        );
        let file;
        counts["file Send, upload"] = await warm(proxy, async () => {
            file = files.pop();
            assert.equal((await alice.upload(`/api${file.url}`, encrypted("file"), fileContent)).status, 200);
        });
        const form = { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: file.sendResponse.accessId };
        let access;
        counts["file Send, access token"] = await warm(proxy, async () => {
            access = (await recorder.call("anyone", "POST", "/identity/connect/token", { form })).body.access_token;
        });
        const fileAccess = `/api/sends/access/file/${file.sendResponse.file.id}`;
        counts["file Send, grant"] = await warm(proxy, async () =>
            assert.equal((await recorder.call("anyone", "POST", fileAccess, { token: access })).status, 200),
        );
        matchesExpected(t, "round-trips.files", counts);
    });
});
