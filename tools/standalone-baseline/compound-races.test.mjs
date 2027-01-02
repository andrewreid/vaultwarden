import assert from "node:assert/strict";
import { test } from "node:test";
import { PASSWORD_HASH, encrypted, signUp } from "./lib.mjs";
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
    const lockedCipher = /SELECT .* FROM "ciphers" WHERE .* FOR UPDATE/s;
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
    const direct = a.proxy.interrupt("hold", /SELECT .* FROM "users_organizations" WHERE .* FOR (?:NO KEY UPDATE|KEY SHARE)/s);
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
            until("the new direct grant waits for the cipher's membership share lock", blocked, 5_000),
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
    const purge = await held(t, proxy, /SELECT .* FROM "ciphers" WHERE .* FOR UPDATE/s,
        () => owner.call("POST", "/api/ciphers/purge", { masterPasswordHash: PASSWORD_HASH }),
        () => owner.ok("PUT", `/api/ciphers/${personal.id}/share`, {
            cipher: login("organization item", { organizationId: org, lastKnownRevisionDate: personal.revisionDate }),
            collectionIds: [collection],
        }));
    assert.equal(purge.status, 200);
    const shared = await owner.ok("GET", `/api/ciphers/${personal.id}`);
    assert.equal(shared.organizationId, org);
    assert.equal(shared.name, encrypted("organization item"));
    const denied = await held(t, proxy, /SELECT .* FROM "users_organizations" WHERE .* FOR SHARE/s,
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
    const denied = await held(t, proxy, /SELECT .* FROM "collections" WHERE .* FOR SHARE/s,
        () => member.call("POST", path, body()), () => access([]));
    assert.equal(denied.status, 400);
    assert.deepEqual((await sync(owner)).ciphers, before);
});
