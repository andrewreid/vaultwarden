import assert from "node:assert/strict";
import { test } from "node:test";
import { randomUUID } from "node:crypto";
import { sql } from "./database.mjs";
import { PASSWORD_HASH, encrypted, signUp, until } from "./lib.mjs";
import { collectionsOf, createOrganization, importData, invite, join, login, needsPostgres, startThroughProxy, sync } from "./through-proxy.mjs";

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
                `AND query LIKE '%FROM "users_organizations"%'`);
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
    const denied = await held(t, proxy, /SELECT .* FROM "organizations" WHERE .* FOR NO KEY UPDATE/s,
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
    const denied = await held(t, proxy, /SELECT .* FROM "users_organizations".*FOR NO KEY UPDATE/s,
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

async function writeMustFence(t, fixture, pattern, write, revoke, options) {
    const { a, b } = fixture;
    const hold = a.proxy.interrupt("hold", pattern, options);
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
            await owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
                name: encrypted("one grant"), externalId: null, users: kind === "direct" ? [{ id: membership }] : [],
                groups: kind === "direct" ? [] : [{ id: group.id, readOnly: false, hidePasswords: false, manage: false }],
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

test("DB-06 a new administrative membership waits until the organization gate commits", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, ownerB, org, membership, group, collection, a, b } = f;
    const newcomer = await signUp(a.recorder, "newly-fenced");
    const inserted = randomUUID();
    await writeMustFence(t, f, /^INSERT INTO "groups"/,
        () => owner.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
            name: "fenced change", externalId: null, users: [membership],
            collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
        }), async () => {
            // Membership insertion is administrative. Its explicit gate must serialize with
            // administration; the weaker parent gate intentionally permits foreign-key KEY SHARE.
            await b.proxy.query(`WITH gate AS MATERIALIZED (SELECT uuid FROM organizations WHERE uuid = '${org}'
                FOR NO KEY UPDATE) INSERT INTO users_organizations SELECT (jsonb_populate_record(NULL::users_organizations,
                to_jsonb(template) || jsonb_build_object('uuid', '${inserted}', 'user_uuid',
                    (SELECT uuid FROM users WHERE email = '${newcomer.account.email}')))).*
                FROM users_organizations template CROSS JOIN (SELECT count(*) FROM gate) fence WHERE template.uuid = '${membership}'`);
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
                    name: "lock timeout group", externalId: null, users: [membership], collections: [],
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
        t.diagnostic(`organization has ${size} memberships; group change n=7 p50=${timings[3].toFixed(1)} max=${timings[6].toFixed(1)}ms; affected editor waits and succeeds`);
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
    const parent = /SELECT .* FROM "users_organizations".*FOR NO KEY UPDATE/s;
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

function assertAdministrativeOrder(trips) {
    const executed = trips.filter((q) => q.kind === "execute");
    const begin = executed.findIndex((q) => /^BEGIN/.test(q.sql));
    const commit = executed.findIndex((q, i) => i > begin && /^COMMIT/.test(q.sql));
    assert.ok(begin >= 0 && commit > begin);
    const body = executed.slice(begin + 1, commit);
    const gate = body.findIndex((q) => /FROM "organizations".*FOR NO KEY UPDATE/s.test(q.sql));
    const members = body.findIndex((q) => /FROM "users_organizations".*ORDER BY.*FOR NO KEY UPDATE/s.test(q.sql));
    assert.ok(gate >= 0 && members > gate, "administrative gate precedes the ordered membership fence");
    assert.match(body[members].sql, /ORDER BY "users_organizations"\."uuid"(?: ASC)? FOR NO KEY UPDATE/);
    assert.ok(!body.some((q) => /FROM "(?:organizations|users)".*FOR UPDATE/s.test(q.sql)));
    assert.ok(!body.some((q) => /^INSERT INTO "users" /.test(q.sql)), "no account upsert below parent locks");
    const dataWrites = body.flatMap((q, i) => /^(?:INSERT INTO|UPDATE|DELETE FROM) "(?!users")/.test(q.sql) ? [i] : []);
    if (dataWrites.length) assert.ok(members < Math.min(...dataWrites), "membership fences precede data writes");
    const revisions = body.flatMap((q, i) => /^UPDATE "users" /.test(q.sql) ? [i] : []);
    for (const revision of revisions) assert.ok(revision > Math.max(...dataWrites), "account revisions follow data writes");
}

test("DB-06 confirmation and My Items provisioning commit together under the administrative gate", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, org, membership, group, collection } = f;
    for (const policy of [3, 5]) await owner.ok("PUT", `/api/organizations/${org}/policies/${policy}`, {
        policy: { enabled: true, data: null }, metadata: { defaultUserCollectionName: encrypted("My Items") },
    });
    const newcomer = await signUp(a.recorder, "confirm-atomic");
    await invite(owner, org, [collection], [newcomer.account.email]);
    const { data } = await owner.ok("GET", `/api/organizations/${org}/users`);
    const id = data.find((m) => m.email === newcomer.account.email).id;
    const confirm = () => owner.call("POST", `/api/organizations/${org}/users/${id}/confirm`, {
        key: encrypted("member key"), defaultUserCollectionName: encrypted("My Items"),
    });
    const reject = a.proxy.interrupt("fail", /^INSERT INTO "collections"/);
    let denied;
    try { denied = await confirm(); } finally { a.proxy.clear(); }
    assert.ok(reject.fired);
    assert.ok(denied.status >= 400);
    assert.deepEqual(await sql(a.recorder.server, `SELECT status FROM users_organizations WHERE uuid='${id}'`), ["1"]);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM collections WHERE org_uuid='${org}'
        AND default_user_uuid=(SELECT user_uuid FROM users_organizations WHERE uuid='${id}')`), ["0"]);
    await sql(a.recorder.server, `CREATE FUNCTION db06_reject_my_items() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'synthetic provisioning deadlock' USING ERRCODE='40P01'; END $$;
        CREATE TRIGGER db06_reject_my_items BEFORE INSERT ON collections FOR EACH ROW
        WHEN (NEW.org_uuid='${org}') EXECUTE FUNCTION db06_reject_my_items()`);
    try {
        const temporary = await confirm();
        assert.equal(temporary.status, 503);
        assert.deepEqual(temporary.body, { error: "temporarily_unavailable" });
        assert.equal(temporary.headers["retry-after"], "5");
        assert.match(temporary.headers["cache-control"], /no-store/);
        assert.deepEqual(await sql(a.recorder.server, `SELECT status FROM users_organizations WHERE uuid='${id}'`), ["1"]);
    } finally {
        await sql(a.recorder.server, "DROP TRIGGER db06_reject_my_items ON collections; DROP FUNCTION db06_reject_my_items()");
    }
    const trips = await a.proxy.record(async () => {
        await writeMustFence(t, f, /^INSERT INTO "collections"/, confirm,
            () => ownerB.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
                name: "during confirmation", externalId: null, users: [membership],
                collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
            }));
    });
    assertAdministrativeOrder(trips);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM users_organizations m JOIN collections c
        ON c.org_uuid=m.org_uuid AND c.default_user_uuid=m.user_uuid WHERE m.uuid='${id}' AND m.status=2`), ["1"]);
});

for (const check of ["status", "policy"]) test(`DB-06 confirmation rechecks ${check} inside its transaction without mail`, needsPostgres, async (t) => {
    const { a, owner, ownerB, org, collection } = await authorityFixture(t);
    const newcomer = await signUp(a.recorder, `confirm-${check}`);
    if (check === "policy") await owner.ok("PUT", `/api/organizations/${org}/policies/0`, { policy: { enabled: false, data: null } });
    await invite(owner, org, [collection], [newcomer.account.email]);
    const { data } = await owner.ok("GET", `/api/organizations/${org}/users`);
    const id = data.find((m) => m.email === newcomer.account.email).id;
    const state = () => sql(a.recorder.server, `SELECT status::text || ':' || akey FROM users_organizations WHERE uuid='${id}'`);
    let before;
    const answer = await held(t, a.proxy, /^BEGIN/,
        () => owner.call("POST", `/api/organizations/${org}/users/${id}/confirm`, { key: encrypted("confirmed key") }),
        async () => {
            // No SMTP is configured: confirmation's preflight checks are skipped. Change the state before its BEGIN.
            if (check === "status") await ownerB.ok("PUT", `/api/organizations/${org}/users/${id}/revoke`);
            // Enabling via the API also revokes accepted members, which would mask a missing policy check.
            // Commit only the policy row to exercise that guard independently of the status guard.
            else await sql(a.recorder.server, `UPDATE org_policies SET enabled=true WHERE org_uuid='${org}' AND atype=0`);
            before = await state();
        });
    assert.equal(answer.status, 400);
    assert.match(answer.body.message, check === "status" ? /invalid state/ : /2FA is required/);
    assert.deepEqual(await state(), before, "the refused confirmation does not change the membership or key");
});

test("DB-06 bulk assignment permits an unrelated member write while held", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, member, org, cipher, collection } = f;
    const other = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("independent item", { organizationId: org }), collectionIds: [collection],
    });
    const destination = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("batch destination"), externalId: null, groups: [], users: [],
    });
    const writer = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
    const trips = await a.proxy.record(async () => {
        const answer = await held(t, a.proxy, /^INSERT INTO "ciphers_collections"/,
            () => owner.call("POST", "/api/ciphers/bulk-collections", {
                organizationId: org, cipherIds: [cipher.id], collectionIds: [destination.id], removeCollections: false,
            }),
            async () => assert.equal((await writer.call("PUT", `/api/ciphers/${other.id}`,
                login("independent edit", { organizationId: org }))).status, 200));
        assert.equal(answer.status, 200);
    });
    assert.ok(!trips.some((q) => q.kind === "execute" && /FROM "organizations".*FOR NO KEY UPDATE/s.test(q.sql)),
        "bulk assignment does not acquire the administrative gate");
    assert.equal((await member.ok("GET", `/api/ciphers/${other.id}`)).name, encrypted("independent edit"));
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers_collections
        WHERE cipher_uuid='${cipher.id}' AND collection_uuid='${destination.id}'`), ["1"]);
});

test("DB-06 bulk assignment fences destination revocation until commit", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, member, org, membership, cipher } = f;
    const destination = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("batch destination"), externalId: null, groups: [],
        users: [{ id: membership, readOnly: false, hidePasswords: false, manage: false }],
    });
    const assign = () => member.call("POST", "/api/ciphers/bulk-collections", {
        organizationId: org, cipherIds: [cipher.id], collectionIds: [destination.id], removeCollections: false,
    });
    await writeMustFence(t, f, /^INSERT INTO "ciphers_collections"/, assign,
        () => ownerB.call("PUT", `/api/organizations/${org}/collections/${destination.id}`, {
            name: encrypted("revoked destination"), externalId: null, groups: [], users: [],
        }));
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers_collections
        WHERE cipher_uuid='${cipher.id}' AND collection_uuid='${destination.id}'`), ["1"]);
    assert.equal((await assign()).status, 404, "after revocation the actor cannot assign to this destination");
});

test("DB-06 member edits serialize with collection edits and bulk access", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, org, membership, collection, group } = f;
    const grant = { id: membership, readOnly: false, hidePasswords: false, manage: false };
    const edit = () => owner.call("PUT", `/api/organizations/${org}/users/${membership}`, {
        type: 2, collections: [{ ...grant, id: collection }], groups: [group.id], permissions: {},
    });
    for (const route of ["collection", "bulk"]) await t.test(route, async () => {
        const trips = await a.proxy.record(async () => {
            await writeMustFence(t, f, /^INSERT INTO "users_collections"/, edit,
                () => route === "collection"
                    ? ownerB.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
                    name: encrypted("concurrent edit"), externalId: null, groups: [], users: [grant],
                })
                    : ownerB.call("POST", `/api/organizations/${org}/collections/bulk-access`, {
                    collectionIds: [collection], groups: [], users: [grant],
                }));
        });
        assertAdministrativeOrder(trips);
    });
});

test("DB-06 item creation uses only actor memberships and fences administration", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, member, ownerB, org, collection, membership } = f;
    const actorId = (await member.ok("GET", "/api/accounts/profile")).id;
    await createOrganization(member);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM users_organizations WHERE user_uuid='${actorId}'`), ["2"]);
    const creating = () => member.call("POST", "/api/ciphers/create", {
        cipher: login("create under authority", { organizationId: org }), collectionIds: [collection],
    });
    const trips = await a.proxy.record(async () => {
        await writeMustFence(t, f, /^INSERT INTO "ciphers"/, creating,
            () => ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    }, { parameters: true });
    const locks = trips.filter((q) => q.kind === "execute" && /FOR (?:NO KEY UPDATE|UPDATE)/.test(q.sql));
    assert.ok(locks.some((q) => /FROM "users_organizations".*user_uuid.*ORDER BY.*FOR NO KEY UPDATE/s.test(q.sql)));
    assert.ok(!locks.some((q) => /FROM "organizations"/.test(q.sql)), "item creation must not take the administrative gate");
    const fence = locks.find((q) => /FROM "users_organizations".*WHERE.*"user_uuid".*FOR NO KEY UPDATE/s.test(q.sql));
    assert.ok(fence.parameters.includes(actorId));
    assert.match(fence.sql, /ORDER BY "users_organizations"\."uuid"(?: ASC)? FOR NO KEY UPDATE/);
});

test("DB-06 shared edits and mixed batches lock current items and every actor fence", needsPostgres, async (t) => {
    await t.test("shared item", async () => {
        const f = await authorityFixture(t);
        const { member, ownerB, org, cipher } = f;
        const trips = await f.a.proxy.record(() => writeMustFence(t, f, /^INSERT INTO "ciphers"/,
            () => member.call("PUT", `/api/ciphers/${cipher.id}`, login("first shared edit", { organizationId: org })),
            () => ownerB.call("PUT", `/api/ciphers/${cipher.id}`, login("second shared edit", { organizationId: org }))));
        const fence = trips.find((q) => q.kind === "execute" && q.sql.startsWith("WITH authority AS MATERIALIZED"));
        assert.ok(fence, "the shared edit fences authority before its cipher");
        assert.match(fence.sql, /ORDER BY uuid(?: ASC)? FOR NO KEY UPDATE/);
    });
    await t.test("personal item precedes a shared item", async () => {
        const f = await authorityFixture(t);
        const { member, ownerB, org, collection, membership } = f;
        const items = await Promise.all([0, 1].map((n) => member.ok("POST", "/api/ciphers", login(`mixed item ${n}`))));
        const [personal, cipher] = items.sort((a, b) => a.id.localeCompare(b.id));
        await member.ok("PUT", `/api/ciphers/${cipher.id}/share`, {
            cipher: login("later shared item", { organizationId: org, lastKnownRevisionDate: cipher.revisionDate }),
            collectionIds: [collection],
        });
        assert.ok(personal.id < cipher.id);
        await writeMustFence(t, f, /^SELECT .* FROM "ciphers" WHERE .*FOR UPDATE/s,
            () => member.call("POST", "/api/ciphers/move", { ids: [cipher.id, personal.id], folderId: null }),
            () => ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    });
});

test("DB-06 trash restore archive and hard delete lock cipher UUIDs in order", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner } = f;
    const items = await Promise.all([0, 1, 2].map((n) => owner.ok("POST", "/api/ciphers", login(`mutation order ${n}`))));
    const ids = items.map((c) => c.id).sort();
    for (const [method, path] of [["PUT", "/api/ciphers/delete"], ["PUT", "/api/ciphers/restore"],
        ["PUT", "/api/ciphers/archive"], ["DELETE", "/api/ciphers"]]) {
        const trips = await a.proxy.record(() => owner.ok(method, path, { ids: [...ids].reverse() }), { parameters: true });
        const locks = trips.filter((q) => q.kind === "execute" && (
            q.sql.startsWith("WITH selected AS MATERIALIZED") || /^SELECT .* FROM "ciphers" WHERE .*FOR UPDATE/s.test(q.sql)
        ));
        // Hard deletion re-locks each parent before removing its companions.
        assert.deepEqual([...new Set(locks.map((q) => q.parameters[0]))], ids, path);
        const users = trips.findIndex((q) => q.kind === "execute" && /^UPDATE "users"/.test(q.sql));
        assert.ok(users > trips.indexOf(locks.at(-1)), "revision users must be written after object locks");
    }
});

test("DB-06 partial folder assignment holds the reference until its link commits", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, ownerB } = f;
    const folder = await owner.ok("POST", "/api/folders", { name: encrypted("partial destination") });
    const cipher = await owner.ok("POST", "/api/ciphers", login("partial folder reference"));
    await writeMustFence(t, f, /^INSERT INTO "folders_ciphers"/,
        () => owner.call("PUT", `/api/ciphers/${cipher.id}/partial`, { folderId: folder.id, favorite: false }),
        () => ownerB.call("DELETE", `/api/folders/${folder.id}`));
    assert.equal((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).folderId, null);
});

test("DB-06 an actual PostgreSQL deadlock returns the exact temporary response and rolls back", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, member, org, cipher } = f;
    const blocker = sql(a.recorder.server, `SET application_name='db06-forced-cycle'; SET deadlock_timeout='30s';
        BEGIN; SELECT uuid FROM users WHERE email='${member.account.email}' FOR NO KEY UPDATE;
        SELECT pg_sleep(3); SELECT uuid FROM ciphers WHERE uuid='${cipher.id}' FOR UPDATE; ROLLBACK`);
    await until("external account lock is held", async () => Number((await sql(a.recorder.server,
        "SELECT count(*) FROM pg_stat_activity WHERE application_name='db06-forced-cycle' AND wait_event='PgSleep'"))[0]) === 1);
    const hold = a.proxy.interrupt("hold", /^INSERT INTO "ciphers"/);
    const writing = member.call("PUT", `/api/ciphers/${cipher.id}`, login("deadlock must roll back", { organizationId: org }));
    try {
        await hold.held;
        await until("external writer waits on the cipher", async () => Number((await sql(a.recorder.server,
            "SELECT count(*) FROM pg_stat_activity WHERE application_name='db06-forced-cycle' AND wait_event_type='Lock'"))[0]) === 1);
    } finally { a.proxy.clear(); }
    const response = await writing;
    await blocker;
    assert.equal(response.status, 503);
    assert.deepEqual(response.body, { error: "temporarily_unavailable" });
    assert.equal(response.headers["retry-after"], "5");
    assert.match(response.headers["cache-control"], /no-store/);
    assert.match(a.recorder.server.log, /deadlock detected/i);
    assert.equal((await member.ok("GET", `/api/ciphers/${cipher.id}`)).name, cipher.name);
    assert.deepEqual(await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'"), ["0"]);
    await member.ok("PUT", `/api/ciphers/${cipher.id}`, login("after deadlock recovery", { organizationId: org }));
});

test("DB-06 bulk access rejects unmanaged collections and a membership revoked before its transaction", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, member, owner, ownerB, org, membership, collection } = f;
    await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("another manageable collection"), externalId: null, groups: [], users: [
            { id: membership, readOnly: false, hidePasswords: false, manage: true },
        ],
    });
    const body = { collectionIds: [collection], groups: [], users: [
        { id: membership, readOnly: true, hidePasswords: true, manage: false },
    ] };
    assert.equal((await member.call("POST", `/api/organizations/${org}/collections/bulk-access`, body)).status, 404);
    await owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
        name: encrypted("managed collection"), externalId: null, groups: [], users: [
            { id: membership, readOnly: false, hidePasswords: false, manage: true },
        ],
    });
    const refused = await held(t, a.proxy, /^BEGIN/, () => member.call("POST", `/api/organizations/${org}/collections/bulk-access`, body),
        () => ownerB.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    assert.equal(refused.status, 400);
    const details = await owner.ok("GET", `/api/organizations/${org}/collections/${collection}/details`);
    assert.equal(details.users.find((u) => u.id === membership).readOnly, false);
});

test("DB-06 bulk assignment rejects other organizations and unconfirmed actors", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, member, org, collection, membership, cipher } = f;
    const other = await createOrganization(owner);
    const [elsewhere] = await collectionsOf(owner, other.id);
    const response = await owner.call("POST", "/api/ciphers/bulk-collections", {
        organizationId: other.id, cipherIds: [cipher.id], collectionIds: [elsewhere], removeCollections: false,
    });
    assert.ok([400, 404].includes(response.status));
    assert.deepEqual((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).collectionIds, [collection]);
    const refused = await held(t, a.proxy, /^BEGIN/, () => member.call("POST", "/api/ciphers/bulk-collections", {
        organizationId: org, cipherIds: [cipher.id], collectionIds: [collection], removeCollections: true,
    }), () => ownerB.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
    assert.equal(refused.status, 400);
    assert.deepEqual((await owner.ok("GET", `/api/ciphers/${cipher.id}`)).collectionIds, [collection]);
});

test("DB-06 organization purge preserves members My Items and deletes shared items", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, member, org, membership, cipher } = f;
    for (const policy of [3, 5]) await owner.ok("PUT", `/api/organizations/${org}/policies/${policy}`, {
        policy: { enabled: true, data: null }, metadata: { defaultUserCollectionName: encrypted("My Items") },
    });
    const [myItems] = await sql(a.recorder.server, `SELECT c.uuid FROM collections c JOIN users_organizations m
        ON c.org_uuid=m.org_uuid AND c.default_user_uuid=m.user_uuid WHERE m.uuid='${membership}'`);
    assert.ok(myItems);
    const personal = await member.ok("POST", "/api/ciphers/create", {
        cipher: login("must survive organization purge", { organizationId: org }), collectionIds: [myItems],
    });
    await owner.ok("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH });
    const kept = await member.ok("GET", `/api/ciphers/${personal.id}`);
    assert.equal(kept.name, personal.name);
    assert.deepEqual(kept.collectionIds, [myItems]);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers WHERE uuid='${cipher.id}'`), ["0"]);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers WHERE uuid='${personal.id}'`), ["1"]);
});

test("DB-06 two folder-only personal purges complete coherently", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, cipher } = f;
    for (const n of [0, 1, 2]) await owner.ok("POST", "/api/folders", { name: encrypted(`purge folder ${n}`) });
    const responses = await Promise.all([owner, ownerB].map((actor) => actor.call("POST", "/api/ciphers/purge", {
        masterPasswordHash: PASSWORD_HASH,
    })));
    assert.deepEqual(responses.map((r) => r.status), [200, 200]);
    assert.deepEqual((await owner.ok("GET", "/api/folders")).data, []);
    assert.ok(await owner.ok("GET", `/api/ciphers/${cipher.id}`), "organization item survives personal purges");
    assert.deepEqual(await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'"), ["0"]);
});

test("DB-06 a later personal batch item transferred while waiting returns exact 503 and retries with a fresh fence", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, org, collection } = f;
    const items = await Promise.all([0, 1].map((n) => owner.ok("POST", "/api/ciphers", login(`personal plan ${n}`))));
    items.sort((left, right) => left.id.localeCompare(right.id));
    const body = { ids: items.map((c) => c.id), folderId: null };
    const response = await held(t, a.proxy, /^SELECT .* FROM "ciphers" WHERE .*FOR UPDATE/s,
        () => owner.call("POST", "/api/ciphers/move", body),
        () => ownerB.ok("PUT", `/api/ciphers/${items[1].id}/share`, {
            cipher: login("transferred later item", { organizationId: org, lastKnownRevisionDate: items[1].revisionDate }),
            collectionIds: [collection],
        }));
    assert.equal(response.status, 503);
    assert.deepEqual(response.body, { error: "temporarily_unavailable" });
    assert.equal(response.headers["retry-after"], "5");
    assert.match(response.headers["cache-control"], /no-store/);
    assert.equal((await owner.ok("GET", `/api/ciphers/${items[0].id}`)).revisionDate, items[0].revisionDate);
    assert.equal((await owner.ok("GET", `/api/ciphers/${items[1].id}`)).organizationId, org);
    assert.deepEqual(await sql(a.recorder.server, "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'"), ["0"]);
    await owner.ok("POST", "/api/ciphers/move", body);
});

test("DB-06 second factor removal fences memberships before the non-key account lock", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, member, owner, ownerB, org, group, membership, collection } = f;
    const { totpCodes } = await import("./authenticators.mjs");
    const enrollment = await member.ok("POST", "/api/two-factor/get-authenticator", { masterPasswordHash: PASSWORD_HASH });
    const [token] = await totpCodes(enrollment.authenticator.key);
    await member.ok("PUT", "/api/two-factor/authenticator", {
        key: enrollment.authenticator.key, token, userVerificationToken: enrollment.userVerificationToken,
    });
    await owner.ok("PUT", `/api/organizations/${org}/policies/0`, { policy: { enabled: true, data: null } });
    const removal = await member.ok("POST", "/api/two-factor/get-authenticator", { masterPasswordHash: PASSWORD_HASH });
    const trips = await a.proxy.record(async () => {
        await writeMustFence(t, f, /^INSERT INTO "users_organizations"/,
            () => member.call("DELETE", "/api/two-factor/authenticator", {
                key: removal.authenticator.key, userVerificationToken: removal.userVerificationToken,
            }),
            () => ownerB.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
                name: "factor removal peer", externalId: null, users: [membership],
                collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
            }));
    });
    const executed = trips.filter((q) => q.kind === "execute");
    const memberships = executed.findIndex((q) => /FROM "users_organizations".*FOR NO KEY UPDATE/s.test(q.sql));
    const account = executed.findIndex((q) => /FROM "users".*FOR NO KEY UPDATE/s.test(q.sql));
    assert.ok(memberships >= 0 && account > memberships);
    assert.ok(!executed.some((q) => /FROM "users".*FOR UPDATE/s.test(q.sql)));
    assert.equal((await member.ok("GET", "/api/two-factor")).data.length, 0);
});

test("DB-06 V2 upgrade writes follow the administrative gate and membership UUID order", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, org, group, membership, collection } = f;
    const another = await signUp(a.recorder, "upgrade-order-member");
    const [second] = await join(owner, org, [collection], [another]);
    const ids = [membership, second].sort();
    const keyId = "00112233445566778899aabbccddeeff";
    await sql(a.recorder.server, `UPDATE users SET key_id='${keyId}' WHERE uuid IN
        (SELECT user_uuid FROM users_organizations WHERE uuid IN ('${ids.join("','")}'));
        UPDATE users_organizations SET v2_upgrade_token='synthetic-token', reset_password_key='synthetic-key'
        WHERE uuid IN ('${ids.join("','")}')`);
    const trips = await a.proxy.record(async () => {
        await writeMustFence(t, f, /^UPDATE "users_organizations"/,
            () => owner.call("POST", `/api/organizations/${org}/users/keys/v2-upgrades`, {
                upgrades: [...ids].reverse().map((id) => ({ organizationUserId: id, userKeyId: keyId, accountRecoveryKey: null })),
            }),
            () => ownerB.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
                name: "upgrade peer", externalId: null, users: [membership, second],
                collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
            }));
    }, { parameters: true });
    const executed = trips.filter((q) => q.kind === "execute");
    const gate = executed.findIndex((q) => /FROM "organizations".*FOR NO KEY UPDATE/s.test(q.sql));
    const members = executed.findIndex((q) => /FROM "users_organizations".*ORDER BY.*FOR NO KEY UPDATE/s.test(q.sql));
    assert.ok(gate >= 0 && members > gate);
    const writes = executed.filter((q) => /^UPDATE "users_organizations"/.test(q.sql));
    assert.equal(writes.length, 2);
    assert.deepEqual(writes.map((q) => q.parameters.find((value) => ids.includes(value))), ids);
    assert.ok(!executed.some((q) => /FROM "organizations".*FOR UPDATE/s.test(q.sql)));
});

test("DB-06 sharing and import take only actor membership fences before writes", needsPostgres, async (t) => {
    for (const kind of ["sharing", "bulk sharing", "import"]) await t.test(kind, async () => {
        const f = await authorityFixture(t);
        const { a, member, owner, ownerB, org, membership, collection } = f;
        const actorId = (await member.ok("GET", "/api/accounts/profile")).id;
        await owner.ok("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted("import authority"), externalId: null, groups: [], users: [
                { id: membership, readOnly: false, hidePasswords: false, manage: true },
            ],
        });
        const personal = await member.ok("POST", "/api/ciphers", login("actor-owned source"));
        const action = () => kind === "sharing"
            ? member.call("PUT", `/api/ciphers/${personal.id}/share`, {
                cipher: login("actor shared", { organizationId: org, lastKnownRevisionDate: personal.revisionDate }),
                collectionIds: [collection],
            })
            : kind === "bulk sharing" ? member.call("PUT", "/api/ciphers/share", {
                ciphers: [{ ...login("bulk actor shared", { organizationId: org }), id: personal.id }],
                collectionIds: [collection],
            })
            : member.call("POST", `/api/ciphers/import-organization?organizationId=${org}`, {
                ...importData(1), collections: [{ id: collection, name: encrypted("import authority") }],
                collectionRelationships: [{ key: 0, value: 0 }],
            });
        const trips = await a.proxy.record(async () => {
            await writeMustFence(t, f, /^INSERT INTO "ciphers"/, action,
                () => ownerB.call("PUT", `/api/organizations/${org}/users/${membership}/revoke`));
        }, { parameters: true });
        const locks = trips.filter((q) => q.kind === "execute" && /FOR (?:NO KEY UPDATE|UPDATE)/.test(q.sql));
        assert.ok(!locks.some((q) => /FROM "organizations"/.test(q.sql)));
        const fence = locks.find((q) => /FROM "users_organizations".*WHERE.*"user_uuid".*FOR NO KEY UPDATE/s.test(q.sql));
        assert.ok(fence?.parameters.includes(actorId), "fence is bounded by the actor user ID");
    });
});


test("DB-06 demotion restoration and ownership policy provision My Items atomically", needsPostgres, async (t) => {
    for (const kind of ["demotion", "restoration", "policy"]) await t.test(kind, async (t) => {
        const f = await authorityFixture(t);
        const { a, owner, org, membership, collection } = f;
        const edit = (type) => owner.call("PUT", `/api/organizations/${org}/users/${membership}`, {
            type, permissions: {}, groups: [],
            collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
            defaultUserCollectionName: encrypted("My Items"),
        });
        const policy = (type) => owner.call("PUT", `/api/organizations/${org}/policies/${type}`, {
            policy: { enabled: true, data: null }, metadata: { defaultUserCollectionName: encrypted("My Items") },
        });
        if (kind === "demotion") assert.equal((await edit(1)).status, 200);
        if (kind === "restoration") await owner.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`);
        assert.equal((await policy(3)).status, 200);
        if (kind !== "policy") assert.equal((await policy(5)).status, 200);
        const state = () => sql(a.recorder.server, `SELECT status::text || ':' || atype::text FROM users_organizations
            WHERE uuid='${membership}'; SELECT enabled::text FROM org_policies WHERE org_uuid='${org}' AND atype=5;
            SELECT count(*) FROM collections WHERE org_uuid='${org}' AND default_user_uuid=
            (SELECT user_uuid FROM users_organizations WHERE uuid='${membership}')`);
        const before = await state();
        const action = () => kind === "demotion" ? edit(2) : kind === "restoration"
            ? owner.call("PUT", `/api/organizations/${org}/users/${membership}/restore/vnext`, { defaultUserCollectionName: encrypted("My Items") })
            : policy(5);
        const fail = a.proxy.interrupt("fail", /^INSERT INTO "collections"/);
        let denied;
        try { denied = await action(); } finally { a.proxy.clear(); }
        assert.ok(fail.fired, `${kind} reaches My Items provisioning`);
        assert.ok(denied.status >= 400);
        assert.deepEqual(await state(), before, `${kind} rolls back its parent change with provisioning`);
        const trips = await a.proxy.record(async () => assert.equal((await action()).status, 200));
        assertAdministrativeOrder(trips);
        assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM collections WHERE org_uuid='${org}'
            AND default_user_uuid=(SELECT user_uuid FROM users_organizations WHERE uuid='${membership}')`), ["1"]);
    });
});

test("DB-08 grant replacement fences affected writers and permits other imports", needsPostgres, async (t) => {
    for (const kind of ["group", "collection", "bulk access"]) await t.test(kind, async (t) => {
        const f = await authorityFixture(t);
        const { a, b, owner, member, org, membership, collection, group, cipher } = f;
        const independent = await signUp(b.recorder, "independent-importer");
        const { id: other } = await owner.ok("POST", `/api/organizations/${org}/collections`, {
            name: encrypted("untouched"), users: [], groups: [],
        });
        const [otherMember] = await join(owner, org, [other], [independent]);
        await owner.ok("PUT", `/api/organizations/${org}/collections/${other}`, {
            name: encrypted("untouched"), users: [{ id: otherMember, manage: true }], groups: [],
        });
        const editor = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
        const grant = { id: membership, readOnly: false };
        const action = {
            group: () => owner.call("PUT", `/api/organizations/${org}/groups/${group.id}`, {
                name: "group replacement", users: [membership], collections: [{ id: collection, readOnly: true }, { id: collection }],
            }),
            collection: () => owner.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
                name: encrypted("collection replacement"), users: [grant, { ...grant, readOnly: true }], groups: [],
            }),
            "bulk access": () => owner.call("POST", `/api/organizations/${org}/collections/bulk-access`, {
                collectionIds: [collection], users: [grant, { ...grant, readOnly: true }], groups: [],
            }),
        }[kind];
        let affected;
        let settled = false;
        const trips = await a.proxy.record(async () => {
            const response = await held(t, a.proxy, kind === "group" ? /^INSERT INTO "groups_users"/ : /^INSERT INTO "users_collections"/,
                action, async () => {
                    affected = editor.call("PUT", `/api/ciphers/${cipher.id}`,
                        login("affected editor", { organizationId: org })).finally(() => { settled = true; });
                    await Promise.race([
                        until("affected editor waits at its membership", async () => {
                            const [count] = await sql(b.recorder.server, `SELECT count(*) FROM pg_stat_activity
                                WHERE application_name = '${f.bApplication}' AND wait_event_type = 'Lock'
                                  AND query LIKE '%FOR NO KEY UPDATE%'`);
                            return Number(count) > 0;
                        }, 4_000),
                        affected.then(({ status }) => { throw new Error(`affected editor overtook grant commit: ${status}`); }),
                    ]);
                    await independent.ok("POST", `/api/ciphers/import-organization?organizationId=${org}`, {
                        ...importData(1), collections: [{ id: other, name: encrypted("untouched") }],
                        collectionRelationships: [{ key: 0, value: 0 }],
                    });
                    assert.equal(settled, false, "affected editor stayed fenced while the other importer committed");
                });
            assert.equal(response.status, 200);
        });
        assertAdministrativeOrder(trips);
        const result = await affected;
        assert.equal(result.status, kind === "group" ? 200 : 400);
        if (kind === "group") {
            assert.deepEqual(await sql(a.recorder.server, `SELECT read_only FROM collections_groups
                WHERE collections_uuid='${collection}' AND groups_uuid='${group.id}'`), ["f"]);
        } else {
            assert.deepEqual(await sql(a.recorder.server, `SELECT uc.read_only FROM users_collections uc
                JOIN users_organizations m ON m.user_uuid=uc.user_uuid
                WHERE m.uuid='${membership}' AND uc.collection_uuid='${collection}'`), ["t"]);
            assert.equal(trips.filter((trip) => trip.kind === "execute" && /FROM "users_organizations".*FOR NO KEY UPDATE/s.test(trip.sql)).length, 1);
            if (kind === "collection") {
                const metadata = trips.find(({ kind, sql }) => kind === "execute" && /^UPDATE "collections"/.test(sql));
                assert.match(metadata?.sql ?? "", /^UPDATE "collections" SET "name" = .*"external_id" = .* WHERE /);
                assert.doesNotMatch(metadata.sql, /SET .*"(org_uuid|default_user_uuid)"/);
            }
        }
    });
});

test("DB-08 purge keeps post-selection creates and shares linked", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, member, org, membership, collection, cipher } = f;
    const editor = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
    const personal = await member.ok("POST", "/api/ciphers", login("share during purge"));
    for (const policy of [3, 5]) await owner.ok("PUT", `/api/organizations/${org}/policies/${policy}`, {
        policy: { enabled: true, data: null }, metadata: { defaultUserCollectionName: encrypted("My Items") },
    });
    const [myItems] = await sql(a.recorder.server, `SELECT c.uuid FROM collections c JOIN users_organizations m
        ON c.org_uuid=m.org_uuid AND c.default_user_uuid=m.user_uuid WHERE m.uuid='${membership}'`);
    const kept = await member.ok("POST", "/api/ciphers/create", {
        cipher: login("protected with shared link", { organizationId: org }), collectionIds: [myItems, collection],
    });
    let created, selectedEdit;
    const trips = await a.proxy.record(async () => {
        const response = await held(t, a.proxy, /^DELETE FROM "ciphers"/,
            () => owner.call("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH }),
            async () => {
            created = await editor.ok("POST", "/api/ciphers/create", {
                cipher: login("created after selection", { organizationId: org }), collectionIds: [collection],
            });
            await editor.ok("PUT", `/api/ciphers/${personal.id}/share`, {
                cipher: login("shared after selection", { organizationId: org }), collectionIds: [collection],
            });
            selectedEdit = editor.call("PUT", `/api/ciphers/${cipher.id}`,
                login("cannot resurrect", { organizationId: org }));
            await Promise.race([
                until("selected edit waits on purge cipher", async () => {
                    const [count] = await sql(b.recorder.server, `SELECT count(*) FROM pg_stat_activity
                        WHERE application_name='${f.bApplication}' AND wait_event_type='Lock' AND query LIKE '%ciphers%'`);
                    return Number(count) > 0;
                }, 4_000),
                selectedEdit.then(({ status }) => { throw new Error(`selected edit overtook purge: ${status}`); }),
            ]);
            });
        assert.equal(response.status, 200);
    });
    const snapshots = trips.filter(({ kind, sql }) => kind === "execute" &&
        /FROM "ciphers" WHERE .*"organization_uuid".* ORDER BY "ciphers"\."uuid"(?: ASC)? FOR UPDATE/.test(sql));
    assert.equal(snapshots.length, 1, "purge locks the complete cipher snapshot in UUID order before deleting companions");
    assert.ok(!trips.some(({ kind, sql }) => kind === "execute" && /^SELECT "ciphers"\."uuid" FROM "ciphers".*FOR UPDATE/s.test(sql)),
        "purge does not relock each parent after locking its snapshot");
    assert.equal((await selectedEdit).status, 400);
    for (const [id, expected] of [[created.id, [collection]], [personal.id, [collection]], [kept.id, [myItems]], [cipher.id, []]]) {
        assert.deepEqual(await sql(a.recorder.server, `SELECT collection_uuid FROM ciphers_collections WHERE cipher_uuid='${id}'`), expected);
    }
});

test("DB-08 bulk access waits for a grantless organization-wide writer and revises the new reader", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, member, membership, org, collection } = f;
    const reader = await signUp(a.recorder, "new-reader");
    const [recipient] = await join(owner, org, [], [reader]);
    await sql(a.recorder.server, `UPDATE users_organizations SET access_all=true WHERE uuid='${membership}'`);
    await sql(a.recorder.server, `DELETE FROM users_collections WHERE collection_uuid='${collection}'
        AND user_uuid=(SELECT user_uuid FROM users_organizations WHERE uuid='${membership}')`);
    await sql(a.recorder.server, `DELETE FROM groups_users WHERE users_organizations_uuid='${membership}'`);
    const before = await reader.ok("GET", "/api/accounts/revision-date");
    await writeMustFence(t, f, /(?:^SELECT "users"\."uuid".*FOR NO KEY UPDATE|^UPDATE "users")/s,
        () => member.call("POST", "/api/ciphers/create", {
            cipher: login("grantless writer's item", { organizationId: org }), collectionIds: [collection],
        }),
        () => ownerB.call("POST", `/api/organizations/${org}/collections/bulk-access`, {
            collectionIds: [collection], users: [{ id: recipient }], groups: [],
        }));
    assert.ok(await reader.ok("GET", "/api/accounts/revision-date") > before);
    assert.ok((await sync(reader)).ciphers.some(({ name }) => name === encrypted("grantless writer's item")));
});

test("DB-08 deletion of an empty collection drains a writer creating its first link", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, owner, ownerB, member, org, membership } = f;
    const { id: destination } = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("empty for deletion"), users: [{ id: membership }], groups: [],
    });
    await writeMustFence(t, f, /^INSERT INTO "ciphers_collections"/,
        () => member.call("POST", "/api/ciphers/create", {
            cipher: login("formerly empty destination", { organizationId: org }), collectionIds: [destination],
        }),
        () => ownerB.call("DELETE", `/api/organizations/${org}/collections/${destination}`));
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers_collections WHERE collection_uuid='${destination}'`), ["0"]);
    assert.equal((await member.call("POST", "/api/ciphers/create", {
        cipher: login("removed destination", { organizationId: org }), collectionIds: [destination],
    })).status, 400);
});

test("DB-08 bulk access leaves collection keys untouched in the opposite link order", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, ownerB, org, collection } = f;
    const { id: other } = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("other destination"), users: [], groups: [],
    });
    const grant = { id: f.membership, manage: true };
    const trips = await b.proxy.record(async () => {
        await writeMustFence(t, f, /^INSERT INTO "ciphers_collections"/,
            () => owner.call("POST", `/api/ciphers/import-organization?organizationId=${org}`, {
                ...importData(2),
                collections: [{ id: collection, name: encrypted("first") }, { id: other, name: encrypted("second") }],
                collectionRelationships: [{ key: 0, value: 0 }, { key: 1, value: 1 }],
            }),
            () => ownerB.call("POST", `/api/organizations/${org}/collections/bulk-access`, {
                collectionIds: [other, collection], users: [grant], groups: [],
            }), { skip: 1 });
    });
    assertAdministrativeOrder(trips);
    assert.ok(!trips.some(({ kind, sql }) => kind === "execute" && /^(?:INSERT INTO|UPDATE) "collections"\s/.test(sql)),
        "bulk access may write grants and revisions, but it must not take a collection write lock");
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM ciphers_collections WHERE collection_uuid='${other}'`), ["1"]);
});

test("DB-08 group replacement plans from the state after waiting for the gate", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, ownerB, member, membership, org, cipher } = f;
    const { id: group } = await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "concurrent group", users: [], collections: [],
    });
    const path = `/api/organizations/${org}/groups/${group}`;
    const commit = a.proxy.interrupt("hold", /^COMMIT/);
    const add = owner.call("PUT", path, { name: "add member", users: [membership], collections: [] });
    const changing = b.proxy.interrupt("hold", /^INSERT INTO "groups"/);
    let remove, writing;
    try {
        await Promise.race([commit.held, add.then(({ status }) => { throw new Error(`group add missed commit barrier: ${status}`); })]);
        remove = ownerB.call("PUT", path, { name: "remove member", users: [], collections: [] });
        await Promise.race([
            until("second group edit waits for the gate", async () => {
                const [count] = await sql(b.recorder.server, `SELECT count(*) FROM pg_stat_activity
                    WHERE application_name='${f.bApplication}' AND wait_event_type='Lock' AND query LIKE '%FROM "organizations"%'`);
                return Number(count) > 0;
            }, 4_000),
            remove.then(({ status }) => { throw new Error(`second group edit overtook the gate: ${status}`); }),
        ]);
        a.proxy.clear();
        await Promise.race([changing.held, remove.then(({ status }) => { throw new Error(`group edit missed write barrier: ${status}`); })]);
        writing = member.call("PUT", `/api/ciphers/${cipher.id}`, login("formerly assigned member", { organizationId: org }));
        await Promise.race([
            until("newly visible old group member is fenced", async () => {
                const [count] = await sql(a.recorder.server, `SELECT count(*) FROM pg_stat_activity
                    WHERE wait_event_type='Lock' AND query LIKE '%WITH authority AS MATERIALIZED%'`);
                return Number(count) > 0;
            }, 4_000),
            writing.then(({ status }) => { throw new Error(`old group member escaped the fence: ${status}`); }),
        ]);
    } finally {
        a.proxy.clear();
        b.proxy.clear();
    }
    for (const request of [add, remove, writing]) assert.equal((await request).status, 200);
    assert.deepEqual(await sql(a.recorder.server, `SELECT count(*) FROM groups_users WHERE groups_uuid='${group}'`), ["0"]);
});

test("DB-08 access-all group changes keep the broad membership fence", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { owner, ownerB, member, org, cipher } = f;
    const request = { name: "access all", users: [], collections: [], accessAll: true };
    const create = () => ownerB.call("POST", `/api/organizations/${org}/groups`, request);
    const write = () => member.call("PUT", `/api/ciphers/${cipher.id}`, login("fenced by access-all change", { organizationId: org }));
    await writeMustFence(t, f, /^INSERT INTO "ciphers"/, write, create);
    const added = await owner.ok("POST", `/api/organizations/${org}/groups`, request);
    await writeMustFence(t, f, /^INSERT INTO "ciphers"/, write,
        () => ownerB.call("PUT", `/api/organizations/${org}/groups/${added.id}`, { ...request, accessAll: false }));
});

test("DB-08 purge does not revise the organization for post-selection My Items", needsPostgres, async (t) => {
    const f = await authorityFixture(t);
    const { a, b, owner, member, org, membership, collection } = f;
    const observer = await signUp(b.recorder, "purge-unaffected-observer");
    await join(owner, org, [], [observer]);
    for (const policy of [3, 5]) await owner.ok("PUT", `/api/organizations/${org}/policies/${policy}`, {
        policy: { enabled: true, data: null }, metadata: { defaultUserCollectionName: encrypted("My Items") },
    });
    const [myItems] = await sql(a.recorder.server, `SELECT c.uuid FROM collections c JOIN users_organizations m
        ON c.org_uuid=m.org_uuid AND c.default_user_uuid=m.user_uuid WHERE m.uuid='${membership}'`);
    const editor = Object.assign(b.recorder.device(member.account, member.name), { id: member.id, token: member.token });
    let created, before;
    const response = await held(t, a.proxy,
        /^SELECT "ciphers_collections".*INNER JOIN "collections".*"default_user_uuid" IS NOT NULL/s,
        () => owner.call("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH }),
        async () => {
            created = await editor.ok("POST", "/api/ciphers/create", {
                cipher: login("post-selection protected item", { organizationId: org }), collectionIds: [myItems, collection],
            });
            before = await observer.ok("GET", "/api/accounts/revision-date");
        });
    assert.equal(response.status, 200);
    assert.equal(await observer.ok("GET", "/api/accounts/revision-date"), before);
    assert.deepEqual((await sql(a.recorder.server, `SELECT collection_uuid FROM ciphers_collections
        WHERE cipher_uuid='${created.id}' ORDER BY collection_uuid`)), [myItems, collection].sort());
});
