import assert from "node:assert/strict";
import { test } from "node:test";
import { randomUUID } from "node:crypto";
import { sql } from "./database.mjs";
import { PASSWORD_HASH, encrypted, signUp, until } from "./lib.mjs";
import { collectionsOf, createOrganization, importData, join, login, needsPostgres, startThroughProxy, sync } from "./through-proxy.mjs";

async function held(t, proxy, pattern, request, meanwhile) {
    const fault = proxy.interrupt("hold", pattern);
    const pending = request();
    const early = pending.then((r) => { throw new Error(`request completed before hold: ${r.status}`); });
    try {
        await Promise.race([fault.held, early]);
        await meanwhile();
    } finally {
        proxy.clear();
    }
    assert.ok(fault.fired);
    return pending;
}

test("DB-06 waiting edits recheck deletion membership direct and group grants", needsPostgres, async (t) => {
    const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MAX_CONNS: "16", ORG_GROUPS_ENABLED: "true" });
    t.after(stop);
    const owner = await signUp(recorder, "db06-owner");
    const member = await signUp(recorder, "db06-member");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const shared = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("original", { organizationId: org }), collectionIds: [collection],
    });
    const lockedCipher = /WITH selected AS MATERIALIZED/s;
    const edit = () => member.call("PUT", `/api/ciphers/${shared.id}`,
        login("stale permission", { organizationId: org, lastKnownRevisionDate: shared.revisionDate }));
    const unchanged = async () => assert.equal((await owner.ok("GET", `/api/ciphers/${shared.id}`)).name, shared.name);
    const collectionData = (users, groups = []) => ({ name: encrypted("collection"), externalId: null, users, groups });
    const grant = { id: membership, readOnly: false, hidePasswords: false, manage: false };
    const setCollection = (users, groups) => owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, collectionData(users, groups));

    const direct = await held(t, proxy, lockedCipher, edit, () => setCollection([{ ...grant, readOnly: true }]));
    assert.equal(direct.status, 400);
    await unchanged();
    await setCollection([grant]);
    const revoked = await held(t, proxy, lockedCipher, edit,
        () => owner.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    assert.equal(revoked.status, 400);
    await unchanged();
    await owner.ok("PUT", `/api/organizations/${org}/users/${membership}/restore`);
    const group = await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "DB-06 group", externalId: null, users: [membership],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    });
    await setCollection([], [{ id: group.id, readOnly: false, hidePasswords: false, manage: false }]);
    assert.equal((await member.call("GET", `/api/ciphers/${shared.id}`)).status, 200);
    const groupRevoked = await held(t, proxy, lockedCipher, edit, () => owner.ok("PUT", `/api/organizations/${org}/groups/${group.id}`, {
        name: "DB-06 group", externalId: null, users: [],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    }));
    assert.equal(groupRevoked.status, 400);
    await unchanged();
    const personal = await owner.ok("POST", "/api/ciphers", login("delete me"));
    const deleted = await held(t, proxy, lockedCipher,
        () => owner.call("PUT", `/api/ciphers/${personal.id}`, login("resurrected")),
        () => owner.ok("DELETE", `/api/ciphers/${personal.id}`));
    assert.equal(deleted.status, 400);
    assert.ok(!(await sync(owner)).ciphers.some((c) => c.id === personal.id));
    const trashed = await owner.ok("POST", "/api/ciphers", login("trash me"));
    const trashRace = await held(t, proxy, lockedCipher,
        () => owner.call("PUT", `/api/ciphers/${trashed.id}`, login("edited after trash")),
        () => owner.ok("PUT", `/api/ciphers/${trashed.id}/delete`));
    assert.equal(trashRace.status, 400);
    const stillTrashed = await owner.ok("GET", `/api/ciphers/${trashed.id}`);
    assert.equal(stillTrashed.name, trashed.name);
    assert.ok(stillTrashed.deletedDate);
    const folder = await owner.ok("POST", "/api/folders", { name: encrypted("waiting rename") });
    const rename = await held(t, proxy, /SELECT .* FROM "folders" WHERE .* FOR UPDATE/s,
        () => owner.call("PUT", `/api/folders/${folder.id}`, { name: encrypted("resurrected folder") }),
        () => owner.ok("DELETE", `/api/folders/${folder.id}`));
    assert.equal(rename.status, 400);
    assert.equal((await owner.call("GET", `/api/folders/${folder.id}`)).status, 400);
});

// Follow-up IAM-04 owns uniform status classification for these legacy reads. The grant
// must never turn into authorization on an error, and the transaction must leave no edit.
test("DB-06 legacy permission read failures deny the edit and preserve rows", needsPostgres, async (t) => {
    const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MAX_CONNS: "8", ORG_GROUPS_ENABLED: "true" });
    t.after(stop);
    const owner = await signUp(recorder, "db06-read-owner");
    const member = await signUp(recorder, "db06-read-member");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("preserved", { organizationId: org }), collectionIds: [collection],
    });
    const folder = await member.ok("POST", "/api/folders", { name: encrypted("not applied") });
    const check = async (name, pattern) => {
        const revision = await member.ok("GET", "/api/accounts/revision-date");
        const fault = proxy.interrupt("cut", pattern);
        let response;
        try {
            response = await member.call("PUT", `/api/ciphers/${cipher.id}`, login("must not commit", {
                organizationId: org, folderId: folder.id, favorite: true, lastKnownRevisionDate: cipher.revisionDate,
            }));
        } finally {
            proxy.clear();
        }
        assert.ok(fault.fired, `${name}: query was reached`);
        assert.ok(response.status >= 400, `${name}: a failed permission read must not authorize an edit`);
        t.diagnostic(`${name}: HTTP ${response.status}`);
        const saved = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
        assert.equal(saved.name, cipher.name);
        assert.equal(saved.revisionDate, cipher.revisionDate);
        assert.equal(await member.ok("GET", "/api/accounts/revision-date"), revision);
        const view = (await sync(member)).ciphers.find((c) => c.id === cipher.id);
        assert.equal(view.folderId, null);
        assert.equal(view.favorite, false);
    };
    await check("direct collection flags", /^SELECT "users_collections"\."read_only"/);
    await check("full-access membership", /^SELECT "users_organizations"\."uuid",/);
    await check("full-access group", /^SELECT "groups"\."access_all"/);
    await check("My Items owners", /^SELECT "collections"\."default_user_uuid"/);
    const group = await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "Read failure group", externalId: null, users: [membership],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    });
    await owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
        name: encrypted("group only"), externalId: null, users: [],
        groups: [{ id: group.id, readOnly: false, hidePasswords: false, manage: false }],
    });
    await check("group collection flags", /^SELECT "collections_groups"\."read_only"/);
});

test("DB-06 an absent direct grant cannot revoke a group edit past its authorization", needsPostgres, async (t) => {
    const a = await startThroughProxy({ DATABASE_MAX_CONNS: "8", ORG_GROUPS_ENABLED: "true" });
    let b;
    t.after(async () => { if (b) await b.stop(); await a.stop(); });
    // Independent connections/proxies with the shared RSA/config namespace used by the fault lab.
    b = await startThroughProxy({ DATABASE_MAX_CONNS: "8", ORG_GROUPS_ENABLED: "true",
        DATA_FOLDER: a.recorder.server.dataFolder, DOMAIN: a.recorder.server.url });
    const owner = await signUp(a.recorder, "db06-absent-owner");
    const member = await signUp(a.recorder, "db06-absent-member");
    const memberB = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [], [member]);
    const group = await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "Absent direct grant", externalId: null, users: [membership],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    });
    assert.ok(group.id);
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("group edit", { organizationId: org }), collectionIds: [collection],
    });
    const direct = a.proxy.interrupt("hold", /^BEGIN/);
    const restriction = owner.call("POST", `/api/organizations/${org}/collections/bulk-access`, {
        collectionIds: [collection], groups: [], users: [{ id: membership, readOnly: true, hidePasswords: false, manage: false }],
    });
    const editHold = b.proxy.interrupt("hold", /^INSERT INTO "ciphers"/);
    let edit;
    try {
        await Promise.race([direct.held, restriction.then((r) => { throw new Error(`grant did not lock its membership (${r.status})`); })]);
        edit = memberB.call("PUT", `/api/ciphers/${cipher.id}`, login("authorized before restriction", {
            organizationId: org, lastKnownRevisionDate: cipher.revisionDate,
        }));
        await Promise.race([editHold.held, edit.then((r) => { throw new Error(`edit did not reach its write (${r.status})`); })]);
        a.proxy.clear();
        const blocked = async () => {
            const rows = await a.proxy.query("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' " +
                "AND query LIKE 'SELECT%users_organizations%FOR NO KEY UPDATE%'");
            return Number(rows[0]?.[0]) > 0;
        };
        const { until } = await import("./lib.mjs");
        await Promise.race([
            until("the new direct grant waits for the cipher's membership fence", blocked, 5_000),
            restriction.then((r) => { throw new Error(`restriction passed the held authorization (${r.status})`); }),
        ]);
    } finally {
        a.proxy.clear();
        b.proxy.clear();
    }
    assert.equal((await edit).status, 200);
    assert.equal((await restriction).status, 200);
    const saved = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
    assert.equal(saved.name, encrypted("authorized before restriction"));
    const denied = await memberB.call("PUT", `/api/ciphers/${cipher.id}`, login("denied after restriction", {
        organizationId: org, lastKnownRevisionDate: saved.revisionDate,
    }));
    assert.equal(denied.status, 400);
});

test("DB-06 waiting purges use current ownership and owner authority", needsPostgres, async (t) => {
    const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MAX_CONNS: "16" });
    t.after(stop);
    const owner = await signUp(recorder, "db06-purge-owner");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const personal = await owner.ok("POST", "/api/ciphers", login("current owner"));
    const purge = await held(t, proxy, /^WITH selected AS MATERIALIZED/s,
        () => owner.call("POST", "/api/ciphers/purge", { masterPasswordHash: PASSWORD_HASH }),
        () => owner.ok("PUT", `/api/ciphers/${personal.id}/share`, {
            cipher: login("organization item", { organizationId: org, lastKnownRevisionDate: personal.revisionDate }),
            collectionIds: [collection],
        }));
    assert.equal(purge.status, 200);
    const shared = await owner.ok("GET", `/api/ciphers/${personal.id}`);
    assert.equal(shared.organizationId, org);
    assert.equal(shared.name, encrypted("organization item"));
    const denied = await held(t, proxy, /SELECT .* FROM "organizations" WHERE .* FOR UPDATE/s,
        () => owner.call("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH }),
        () => proxy.query(`UPDATE users_organizations SET status = -1 WHERE org_uuid = '${org}'`));
    assert.equal(denied.status, 400);
    await proxy.query(`UPDATE users_organizations SET status = 2 WHERE org_uuid = '${org}'`);
    assert.deepEqual(await owner.ok("GET", `/api/ciphers/${shared.id}`), shared);
});


test("DB-06 waiting imports use current collection authority", needsPostgres, async (t) => {
    const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MAX_CONNS: "16" });
    t.after(stop);
    const owner = await signUp(recorder, "db06-import-owner");
    const member = await signUp(recorder, "db06-import-member");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const access = (users) => owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
        name: encrypted("import target"), externalId: null, groups: [], users,
    });
    await access([{ id: membership, readOnly: false, hidePasswords: false, manage: true }]);
    const body = () => ({ ...importData(1), collections: [{ id: collection, name: encrypted("existing target") }],
        collectionRelationships: [{ key: 0, value: 0 }] });
    const path = `/api/ciphers/import-organization?organizationId=${org}`;
    await member.ok("POST", path, body());
    const before = (await sync(owner)).ciphers;
    const denied = await held(t, proxy, /SELECT .* FROM "organizations" WHERE .* FOR UPDATE/s,
        () => member.call("POST", path, body()), () => access([]));
    assert.equal(denied.status, 400);
    assert.deepEqual((await sync(owner)).ciphers, before);
});

async function authorityFixture(t) {
    const tag = randomUUID();
    const bApplication = `db06-authority-b-${tag}`;
    const a = await startThroughProxy({ DATABASE_MAX_CONNS: "24", ORG_GROUPS_ENABLED: "true",
        DATABASE_CONN_INIT: `SET application_name = 'db06-authority-a-${tag}'` });
    let b;
    t.after(async () => { if (b) await b.stop(); await a.stop(); });
    b = await startThroughProxy({ DATABASE_MAX_CONNS: "24", ORG_GROUPS_ENABLED: "true",
        DATABASE_CONN_INIT: `SET application_name = '${bApplication}'`,
        DATA_FOLDER: a.recorder.server.dataFolder, DOMAIN: a.recorder.server.url });
    const owner = await signUp(a.recorder, "authority-owner");
    const member = await signUp(a.recorder, "authority-member");
    const clone = (device) => Object.assign(b.recorder.device(device.account, device.name), { id: device.id, token: device.token });
    const ownerB = clone(owner);
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const group = await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "authority group", externalId: null, users: [membership],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    });
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("authority original", { organizationId: org }), collectionIds: [collection],
    });
    return { a, b, bApplication, owner, ownerB, member, org, collection, membership, group, cipher };
}

async function writeMustFence(t, fixture, pattern, write, revoke) {
    const { a, b } = fixture;
    const hold = a.proxy.interrupt("hold", pattern);
    const writing = write();
    let revoking;
    let settled = false;
    try {
        await Promise.race([hold.held, writing.then((r) => { throw new Error(`write missed its barrier: ${r.status}`); })]);
        revoking = revoke().finally(() => { settled = true; });
        await Promise.race([
            until("revocation waits on the held authority", async () => {
                assert.equal(settled, false, "revocation overtook an authorized write");
                const rows = await sql(b.recorder.server, `SELECT count(*) FROM pg_stat_activity
                    WHERE application_name = '${fixture.bApplication}' AND wait_event_type = 'Lock'`);
                return Number(rows[0]) > 0;
            }, 4_000),
            revoking.then((r) => { throw new Error(`revocation did not wait: ${r.status}`); }),
        ]);
    } finally { a.proxy.clear(); }
    assert.equal((await writing).status, 200);
    assert.equal((await revoking).status, 200);
}

test("DB-06 held writes fence direct group member and collection revocations", needsPostgres, async (t) => {
    for (const kind of ["direct", "group-membership", "member", "member-delete", "group-delete", "collection-delete"]) {
        await t.test(kind, async (t) => {
            const f = await authorityFixture(t);
            const { owner, ownerB, member, org, collection, membership, group, cipher } = f;
            if (kind !== "direct") await owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
                name: encrypted("group only"), externalId: null, users: [],
                groups: [{ id: group.id, readOnly: false, hidePasswords: false, manage: false }],
            });
            const revoke = {
                direct: () => ownerB.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
                    name: encrypted("revoked"), externalId: null, users: [], groups: [],
                }),
                "group-membership": () => ownerB.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
                    name: "authority group", externalId: null, users: [],
                    collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
                }),
                member: () => ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`),
                "member-delete": () => ownerB.call("DELETE", `/api/organizations/${org}/users/${membership}`),
                "group-delete": () => ownerB.call("DELETE", `/api/organizations/${org}/groups/${group.id}`),
                "collection-delete": () => ownerB.call("DELETE", `/api/organizations/${org}/collections/${collection}`),
            }[kind];
            await writeMustFence(t, f, /^INSERT INTO "ciphers"/, () => member.call("PUT", `/api/ciphers/${cipher.id}`,
                login("authorized write", { organizationId: org, lastKnownRevisionDate: cipher.revisionDate })), revoke);
            const saved = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
            assert.equal(saved.name, encrypted("authorized write"));
            assert.equal((await member.call("PUT", `/api/ciphers/${cipher.id}`, login("denied after revocation", {
                organizationId: org, lastKnownRevisionDate: saved.revisionDate,
            }))).status, 400);
        });
    }
});

test("DB-06 both bulk collection routes check authority inside their transaction", needsPostgres, async (t) => {
    for (const route of ["bulk-collections", "bulk-shared-folders"]) await t.test(route, async (t) => {
        const f = await authorityFixture(t);
        const { a, owner, ownerB, member, org, collection, membership, cipher } = f;
        const [destination] = await owner.ok("POST", `/api/organizations/${org}/collections`, {
            name: encrypted("destination"), externalId: null, groups: [],
            users: [{ id: membership, readOnly: false, hidePasswords: false, manage: false }],
        }).then((c) => [c.id]);
        const body = route === "bulk-collections"
            ? { organizationId: org, cipherIds: [cipher.id], collectionIds: [destination], removeCollections: false }
            : { organizationId: org, cipherIds: [cipher.id], sharedFolderIds: [destination], removeSharedFolders: false };
        const response = await held(t, a.proxy, /^BEGIN/, () => member.call("POST", `/api/ciphers/${route}`, body),
            () => ownerB.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
        assert.ok([400, 404].includes(response.status));
        assert.deepEqual((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).collectionIds, [collection]);
        await ownerB.ok("PUT", `/api/organizations/${org}/users/${membership}/restore`);
        for (const restrictions of [{ readOnly: true, hidePasswords: false }, { readOnly: false, hidePasswords: true }]) {
            await ownerB.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
                name: encrypted("restricted source"), externalId: null, groups: [],
                users: [{ id: membership, ...restrictions, manage: false }],
            });
            assert.equal((await member.call("POST", `/api/ciphers/${route}`, body)).status, 404);
            assert.deepEqual((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).collectionIds, [collection]);
        }
        await ownerB.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted("writable source"), externalId: null, groups: [],
            users: [{ id: membership, readOnly: false, hidePasswords: false, manage: false }],
        });
        await writeMustFence(t, f, /^INSERT INTO "ciphers_collections"/,
            () => member.call("POST", `/api/ciphers/${route}`, body),
            () => ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    });
});

test("DB-06 folder references remain locked through the cipher write", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, ownerB } = f;
    const folder = await owner.ok("POST", "/api/folders", { name: encrypted("destination") });
    const cipher = await owner.ok("POST", "/api/ciphers", login("personal"));
    await writeMustFence(t, f, /^INSERT INTO "ciphers"/,
        () => owner.call("PUT", `/api/ciphers/${cipher.id}`, login("moved", { folderId: folder.id,
            lastKnownRevisionDate: cipher.revisionDate })),
        () => ownerB.call("DELETE", `/api/folders/${folder.id}`));
    assert.equal((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).folderId, null);
});

test("DB-06 scheduled purges recheck restored ciphers and extended Sends", needsPostgres, async (t) => {
    for (const kind of ["cipher", "send"]) await t.test(kind, async (t) => {
        const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MAX_CONNS: "16", JOB_POLL_INTERVAL_MS: "100",
            TRASH_AUTO_DELETE_DAYS: "1", TRASH_PURGE_SCHEDULE: "* * * * * *", SEND_PURGE_SCHEDULE: "* * * * * *" });
        t.after(stop);
        const owner = await signUp(recorder, `due-${kind}`);
        const { sendData } = await import("./through-proxy.mjs");
        const item = kind === "cipher" ? await owner.ok("POST", "/api/ciphers", login("keep restored"))
            : await owner.ok("POST", "/api/sends", sendData(recorder));
        if (kind === "cipher") await owner.ok("PUT", `/api/ciphers/${item.id}/delete`);
        const barrier = proxy.interrupt("hold", kind === "cipher" ? /^WITH selected AS MATERIALIZED/s : /^SELECT .*FROM "sends".*FOR UPDATE/s);
        try {
            await proxy.query(kind === "cipher"
                ? `UPDATE ciphers SET deleted_at = now() - interval '3 days' WHERE uuid = '${item.id}'`
                : `UPDATE sends SET deletion_date = now() - interval '1 minute' WHERE uuid = '${item.id}'`);
            await barrier.held;
            if (kind === "cipher") await owner.ok("PUT", `/api/ciphers/${item.id}/restore`);
            else await owner.ok("PUT", `/api/sends/${item.id}`, sendData(recorder));
        } finally { proxy.clear(); }
        const { setTimeout: delay } = await import("node:timers/promises");
        await delay(1500);
        const saved = await owner.ok("GET", kind === "cipher" ? `/api/ciphers/${item.id}` : `/api/sends/${item.id}`);
        if (kind === "cipher") assert.equal(saved.deletedDate, null);
        else assert.ok(Date.parse(saved.deletionDate) > Date.now());
    });
});

test("DB-06 a new membership waits until the administrative fence commits", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, ownerB, org, membership, group, collection, a, b } = f;
    const newcomer = await signUp(a.recorder, "newly-fenced");
    const inserted = randomUUID();
    await writeMustFence(t, f, /^INSERT INTO "groups"/,
        () => owner.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
            name: "fenced change", externalId: null, users: [membership],
            collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
        }), async () => {
            // Exercise the database FK gate directly: an API save also fences existing memberships,
            // which would mask a missing parent gate. No pre-existing membership row represents this user.
            await b.proxy.query(`INSERT INTO users_organizations SELECT (jsonb_populate_record(NULL::users_organizations,
                to_jsonb(template) || jsonb_build_object('uuid', '${inserted}', 'user_uuid',
                    (SELECT uuid FROM users WHERE email = '${newcomer.account.email}')))).*
                FROM users_organizations template WHERE template.uuid = '${membership}'`);
            return { status: 200 };
        });
    const rows = await b.proxy.query(`SELECT count(*) FROM users_organizations WHERE org_uuid = '${org}' AND user_uuid IN
        (SELECT uuid FROM users WHERE email = '${newcomer.account.email}')`);
    assert.equal(Number(rows[0][0]), 1);
});

test("DB-06 a transfer invalidating a selected personal lock returns the exact temporary response", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, ownerB, org, collection } = f;
    const cipher = await owner.ok("POST", "/api/ciphers", login("selected personal"));
    const hold = b.proxy.interrupt("hold", /^INSERT INTO "ciphers"/);
    const sharing = ownerB.call("PUT", `/api/ciphers/${cipher.id}/share`, {
        cipher: login("committed organization", { organizationId: org, lastKnownRevisionDate: cipher.revisionDate }),
        collectionIds: [collection],
    });
    let editing;
    try {
        await hold.held; // The share owns the row lock but has not changed the visible row yet.
        editing = owner.call("PUT", `/api/ciphers/${cipher.id}`, login("must not write", {
            lastKnownRevisionDate: cipher.revisionDate,
        }));
        await until("the personal snapshot waits for its row lock", async () => {
            const rows = await a.proxy.query("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE 'WITH selected%'");
            return Number(rows[0][0]) > 0;
        });
    } finally { b.proxy.clear(); }
    assert.equal((await sharing).status, 200);
    const response = await editing;
    assert.equal(response.status, 503);
    assert.deepEqual(response.body, { error: "temporarily_unavailable" });
    assert.equal(response.headers["retry-after"], "5");
    assert.match(response.headers["cache-control"], /no-store/);
    const shared = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
    assert.equal(shared.organizationId, org);
    assert.equal(shared.name, encrypted("committed organization"));
    const open = await a.proxy.query("SELECT count(*) FROM pg_stat_activity WHERE state = 'idle in transaction'");
    assert.equal(Number(open[0][0]), 0);
    await owner.ok("PUT", `/api/ciphers/${cipher.id}`, login("fresh organization edit", {
        organizationId: org, lastKnownRevisionDate: shared.revisionDate,
    }));
});

test("DB-06 PostgreSQL membership lock timeout returns temporary failure and permits recovery", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, member, ownerB, org, membership, cipher } = f;
    for (const route of ["member revoke", "group create"]) {
        const hold = a.proxy.interrupt("hold", /^INSERT INTO "ciphers"/);
        const writing = member.call("PUT", `/api/ciphers/${cipher.id}`, login("bounded wait", { organizationId: org }));
        try {
            await hold.held;
            const started = Date.now();
            const response = route === "member revoke"
                ? await ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`)
                : await ownerB.call("POST", `/api/organizations/${org}/groups`, {
                    name: "lock timeout group", externalId: null, users: [], collections: [],
                });
            assert.equal(response.status, 503, route);
            assert.deepEqual(response.body, { error: "temporarily_unavailable" });
            assert.equal(response.headers["retry-after"], "5");
            assert.match(response.headers["cache-control"], /no-store/);
            assert.ok(Date.now() - started >= 4500 && Date.now() - started < 15_000);
            assert.match(b.recorder.server.log, /lock timeout/i, "PostgreSQL reports the lock-timeout cause");
        } finally { a.proxy.clear(); }
        assert.equal((await writing).status, 200);
    }
    const open = await b.proxy.query("SELECT count(*) FROM pg_stat_activity WHERE state = 'idle in transaction'");
    assert.equal(Number(open[0][0]), 0);
    await ownerB.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`);
    assert.equal((await member.call("PUT", `/api/ciphers/${cipher.id}/partial`, { favorite: true })).status, 400);
});

test("DB-06 PostgreSQL lock timeout resets on commit rollback and pool reuse", {
    skip: needsPostgres.skip || (!process.env.VW_BASELINE_TEST_BIN && "needs VW_BASELINE_TEST_BIN"),
}, async () => {
    const { execFile } = await import("node:child_process");
    const { promisify } = await import("node:util");
    const { stdout } = await promisify(execFile)(process.env.VW_BASELINE_TEST_BIN, ["--ignored", "--exact",
        "db::tests::compound_lock_timeout_does_not_escape_the_transaction"], { env: process.env });
    assert.match(stdout, /1 passed; 0 failed/);
});

test("DB-06 destination collection authority remains fenced through sharing", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { member, ownerB, org, collection, membership } = f;
    const personal = await member.ok("POST", "/api/ciphers", login("share destination"));
    await writeMustFence(t, f, /^INSERT INTO "ciphers"/,
        () => member.call("PUT", `/api/ciphers/${personal.id}/share`, {
            cipher: login("shared destination", { organizationId: org, lastKnownRevisionDate: personal.revisionDate }),
            collectionIds: [collection],
        }),
        () => ownerB.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted("read only destination"), externalId: null, groups: [],
            users: [{ id: membership, readOnly: true, hidePasswords: false, manage: false }],
        }));
    assert.equal((await member.call("PUT", `/api/ciphers/${personal.id}/partial`, { favorite: true })).status, 200);
    // A personal favorite remains valid with read access; content modification is refused.
    assert.equal((await member.call("PUT", `/api/ciphers/${personal.id}`, login("denied", { organizationId: org }))).status, 400);
});

test("DB-06 authority fence cost at 1000 and 5000 organization members", needsPostgres, async (t) => {
    for (const size of [1000, 5000]) await t.test(`${size} members`, async (t) => {
        const f = await authorityFixture(t);
        const { a, b, owner, member, org, collection, membership, group, cipher } = f;
        const prefix = `cost-${size}-${org.slice(0, 8)}-`;
        await a.proxy.query(`INSERT INTO users SELECT (jsonb_populate_record(NULL::users, to_jsonb(template) ||
            jsonb_build_object('uuid', '${prefix}' || n, 'email', '${prefix}' || n || '@example.invalid'))).*
            FROM users template CROSS JOIN generate_series(1, ${size - 2}) n WHERE template.email = '${owner.account.email}'`);
        await a.proxy.query(`INSERT INTO users_organizations SELECT (jsonb_populate_record(NULL::users_organizations,
            to_jsonb(template) || jsonb_build_object('uuid', '${prefix}' || n, 'user_uuid', '${prefix}' || n))).*
            FROM users_organizations template CROSS JOIN generate_series(1, ${size - 2}) n WHERE template.uuid = '${membership}'`);
        const count = await a.proxy.query(`SELECT count(*) FROM users_organizations WHERE org_uuid = '${org}'`);
        assert.equal(Number(count[0][0]), size);
        const change = () => owner.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
            name: "large organization", externalId: null, users: [membership],
            collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
        });
        const timings = [];
        for (let i = 0; i < 7; i++) {
            const start = performance.now();
            assert.equal((await change()).status, 200);
            timings.push(performance.now() - start);
        }
        timings.sort((x, y) => x - y);
        const memberB = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
        await writeMustFence(t, f, /^INSERT INTO "groups"/, change,
            () => memberB.call("PUT", `/api/ciphers/${cipher.id}`, login("after large fence", { organizationId: org })));
        t.diagnostic(`administrative fence: ${size} membership rows plus one organization row; group change n=7 p50=${timings[3].toFixed(1)} max=${timings[6].toFixed(1)}ms; concurrent editor waits and succeeds`);
    });
});

test("DB-06 bulk share move and collection assignment lock item UUIDs in order", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, org, collection } = f;
    const personal = await Promise.all([0, 1, 2, 3].map((n) => owner.ok("POST", "/api/ciphers", login(`ordered ${n}`))));
    const ids = personal.map((c) => c.id).sort();
    const lockedIds = (trips) => trips.filter((q) => q.kind === "execute" && (
        q.sql.startsWith("WITH selected AS MATERIALIZED") || /^SELECT .* FROM "ciphers" WHERE .*FOR UPDATE/s.test(q.sql)
    )).map((q) => q.parameters[0]);
    const moving = await a.proxy.record(() => owner.ok("POST", "/api/ciphers/move", {
        ids: [...ids].reverse(), folderId: null,
    }), { parameters: true });
    assert.deepEqual(lockedIds(moving), ids);
    const sharing = await a.proxy.record(() => owner.ok("PUT", "/api/ciphers/share", {
        ciphers: [...personal].sort((a, b) => b.id.localeCompare(a.id)).map((c) => login("shared in order", {
            id: c.id, organizationId: org, lastKnownRevisionDate: c.revisionDate,
        })), collectionIds: [collection],
    }), { parameters: true });
    // Bulk share locks the full set before its nested per-item coordinators reload them.
    assert.deepEqual(lockedIds(sharing).slice(0, ids.length), ids);
    const assigning = await a.proxy.record(() => owner.ok("POST", "/api/ciphers/bulk-collections", {
        cipherIds: [...ids].reverse(), collectionIds: [collection], organizationId: org, removeCollections: true,
    }), { parameters: true });
    assert.deepEqual(lockedIds(assigning), ids);
});

test("DB-06 waiting saves and empty-item imports require a current confirmed membership", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, org } = f;
    const parent = /SELECT .* FROM "organizations" WHERE .* FOR UPDATE/s;
    const status = (value) => a.proxy.query(`UPDATE users_organizations SET status = ${value}
        WHERE org_uuid = '${org}' AND user_uuid IN (SELECT uuid FROM users WHERE email = '${owner.account.email}')`);
    for (const kind of ["save", "import"]) {
        const before = await sync(owner);
        const denied = await held(t, a.proxy, parent,
            () => kind === "save" ? owner.call("POST", "/api/ciphers", login("not confirmed", { organizationId: org }))
                : owner.call("POST", `/api/ciphers/import-organization?organizationId=${org}`, {
                    ...importData(0), collections: [], collectionRelationships: [],
                    folders: [{ name: encrypted("must not import folder") }],
                }),
            () => status(-1));
        await status(2);
        assert.equal(denied.status, 400, kind);
        const after = await sync(owner);
        assert.deepEqual(after.ciphers, before.ciphers);
        assert.deepEqual(after.folders, before.folders);
    }
});

test("DB-06 organization purge keeps owner authority fenced until row deletion commits", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, org, b, cipher } = f;
    await writeMustFence(t, f, /^DELETE FROM "ciphers"/,
        () => owner.call("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH }),
        async () => {
            await b.proxy.query(`UPDATE users_organizations SET status = -1 WHERE org_uuid = '${org}'
                AND user_uuid IN (SELECT uuid FROM users WHERE email = '${owner.account.email}')`);
            return { status: 200 };
        });
    const rows = await b.proxy.query(`SELECT count(*) FROM ciphers WHERE uuid = '${cipher.id}'`);
    assert.equal(Number(rows[0][0]), 0);
});

test("DB-06 upload reloads a reservation deleted after its initial lookup", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB } = f;
    const cipher = await owner.ok("POST", "/api/ciphers", login("reservation race"));
    const record = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("reservation"), fileSize: 10, key: encrypted("key"),
    });
    const { fileContent } = await import("./through-proxy.mjs");
    const response = await held(t, a.proxy, /^WITH selected AS MATERIALIZED/s,
        () => owner.upload(`/api${record.url}`, encrypted("reservation"), fileContent),
        () => ownerB.ok("DELETE", `/api/ciphers/${cipher.id}/attachment/${record.attachmentId}`));
    assert.equal(response.status, 400);
    const rows = await a.proxy.query(`SELECT count(*) FROM attachments WHERE id = '${record.attachmentId}'`);
    assert.equal(Number(rows[0][0]), 0);
    const { access } = await import("node:fs/promises");
    await assert.rejects(access(`${a.recorder.server.dataFolder}/attachments/${cipher.id}/${record.attachmentId}`), { code: "ENOENT" });
});

test("DB-06 personal edit keeps nineteen round trips and adds no membership locks", needsPostgres, async (t) => {
    const { recorder, proxy, stop } = await startThroughProxy({ DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "1" });
    t.after(stop);
    const owner = await signUp(recorder, "personal-fast-path");
    const cipher = await owner.ok("POST", "/api/ciphers", login("personal fast path"));
    const edit = () => owner.ok("PUT", `/api/ciphers/${cipher.id}`, login("personal update"));
    await edit();
    const trips = await proxy.record(edit);
    assert.equal(trips.length, 19);
    const lock = trips.find((q) => q.kind === "execute" && q.sql.startsWith("WITH selected AS MATERIALIZED"));
    assert.ok(lock);
    assert.doesNotMatch(lock.sql, /users_organizations|groups|collections|FOR SHARE/);
    assert.ok(!trips.some((q) => q.kind === "execute" && /users_organizations/.test(q.sql) && /FOR (?:NO KEY UPDATE|UPDATE|SHARE)/.test(q.sql)));
});

test("DB-06 deletion invalidating a selected personal lock retains the missing-item response without resurrection", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, ownerB } = f;
    const cipher = await owner.ok("POST", "/api/ciphers", login("personal deletion snapshot"));
    const hold = b.proxy.interrupt("hold", /^DELETE FROM "ciphers"/);
    const deleting = ownerB.call("DELETE", `/api/ciphers/${cipher.id}`);
    let editing;
    try {
        await hold.held;
        editing = owner.call("PUT", `/api/ciphers/${cipher.id}`, login("must not resurrect", {
            lastKnownRevisionDate: cipher.revisionDate,
        }));
        await until("the selected personal row waits behind deletion", async () => {
            const rows = await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE 'WITH selected%'");
            return Number(rows[0]) > 0;
        });
    } finally { b.proxy.clear(); }
    assert.equal((await deleting).status, 200);
    const response = await editing;
    assert.equal(response.status, 400);
    assert.match(response.body.message, /Cipher doesn't exist/);
    const retry = await owner.call("PUT", `/api/ciphers/${cipher.id}`, login("same edit retried", {
        lastKnownRevisionDate: cipher.revisionDate,
    }));
    assert.equal(retry.status, 400);
    assert.match(retry.body.message, /Cipher doesn't exist/);
    assert.equal((await owner.call("GET", `/api/ciphers/${cipher.id}`)).status, 400);
    const rows = await sql(a.recorder.server, `SELECT count(*) FROM ciphers WHERE uuid = '${cipher.id}'`);
    assert.deepEqual(rows, ["0"]);
    const open = await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'");
    assert.deepEqual(open, ["0"]);
    await owner.ok("POST", "/api/ciphers", login("after deletion snapshot recovery"));
});

test("DB-06 bulk move locks every cipher before its folder while an edit and folder deletion race", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, ownerB } = f;
    const folder = await owner.ok("POST", "/api/folders", { name: encrypted("bulk destination") });
    const ciphers = await Promise.all([0, 1].map((n) => owner.ok("POST", "/api/ciphers", login(`bulk folder race ${n}`))));
    ciphers.sort((left, right) => left.id.localeCompare(right.id));
    const cipherLock = /^(?:WITH selected AS MATERIALIZED|SELECT .* FROM "ciphers" WHERE .*FOR UPDATE)/s;
    const hold = b.proxy.interrupt("hold", cipherLock, { skip: 1 });
    const trips = await b.proxy.record(async () => {
        const moving = ownerB.call("POST", "/api/ciphers/move", {
            ids: ciphers.map((c) => c.id).reverse(), folderId: folder.id,
        });
        let editing, deleted;
        try {
            await Promise.race([hold.held, moving.then((response) => {
                throw new Error(`bulk move finished before the second cipher barrier: ${response.status}`);
            })]);
            editing = owner.call("PUT", `/api/ciphers/${ciphers[0].id}`, login("waiting single edit", { folderId: folder.id }));
            await until("single edit waits behind the bulk cipher lock", async () => {
                const rows = await sql(a.recorder.server, `SELECT count(*) FROM pg_stat_activity
                    WHERE application_name LIKE 'db06-authority-a-%' AND wait_event_type = 'Lock'
                    AND query LIKE 'WITH selected%'`);
                return Number(rows[0]) > 0;
            });
            // Neither cipher operation may already hold the destination folder reference.
            deleted = await owner.call("DELETE", `/api/folders/${folder.id}`);
        } finally { b.proxy.clear(); }
        const [move, edit] = await Promise.all([moving, editing]);
        assert.equal(deleted.status, 200);
        assert.equal(move.status, 400);
        assert.match(move.body.message, /Invalid folder/);
        assert.equal(edit.status, 400);
        assert.match(edit.body.message, /Invalid folder/);
    });
    const executed = trips.filter((q) => q.kind === "execute");
    const cipherLocks = executed.flatMap((q, index) => cipherLock.test(q.sql) ? [index] : []);
    const folderLock = executed.findIndex((q) => /FROM "folders".*FOR SHARE/s.test(q.sql));
    assert.equal(cipherLocks.length, 2);
    assert.ok(folderLock > cipherLocks.at(-1), "all cipher locks must precede the folder reference");
    for (const cipher of ciphers) {
        const current = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
        assert.equal(current.folderId, null);
        assert.equal(current.name, cipher.name);
        assert.equal(current.revisionDate, cipher.revisionDate);
    }
    assert.deepEqual(await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'"), ["0"]);
    const recovery = await owner.ok("POST", "/api/folders", { name: encrypted("new bulk destination") });
    await owner.ok("POST", "/api/ciphers/move", { ids: ciphers.map((c) => c.id), folderId: recovery.id });
    for (const cipher of ciphers) assert.equal((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).folderId, recovery.id);
});
