import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";

import { admin, sql, withRowLock } from "./database.mjs";
import { EXTERNAL_URL, Recorder, Server, encrypted, signUp, until } from "./lib.mjs";
import { collectionsOf, createOrganization, fileContent, fileSendData, importData, join, login, sendData, sync } from "./through-proxy.mjs";

const local = { skip: EXTERNAL_URL && "requires an isolated database and server" };
const backend = process.env.VW_BASELINE_DATABASE_URL?.split(":")[0] ?? "sqlite";

// Fail a particular row statement, on each backend, without changing production code. Other
// baseline files share the database: every trigger is restricted to this fixture's synthetic row.
async function rejecting(server, table, operation, column, value, action) {
    assert.match(table + column, /^[a-z_]+$/);
    assert.ok(!value.includes("'"));
    const name = `db06_${randomBytes(6).toString("hex")}`;
    const row = operation === "DELETE" ? "OLD" : "NEW";
    const when = `${row}.${column} = '${value}'`;
    if (backend === "postgresql") {
        await sql(server, `CREATE FUNCTION ${name}() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN IF ${when} THEN RAISE EXCEPTION 'DB-06 interruption' USING ERRCODE = '40001'; END IF;
            RETURN ${row}; END $$;
            CREATE TRIGGER ${name} BEFORE ${operation} ON ${table} FOR EACH ROW EXECUTE FUNCTION ${name}()`);
    } else if (backend === "mysql") {
        await admin(`DELIMITER //
            CREATE TRIGGER ${name} BEFORE ${operation} ON ${table} FOR EACH ROW BEGIN
            IF ${when} THEN SIGNAL SQLSTATE '40001' SET MESSAGE_TEXT = 'DB-06 interruption', MYSQL_ERRNO = 1213; END IF; END//
            DELIMITER ;`);
    } else {
        await sql(server, `CREATE TRIGGER ${name} BEFORE ${operation} ON ${table} WHEN ${when}
            BEGIN SELECT RAISE(ABORT, 'DB-06 interruption'); END`);
    }
    try {
        const answer = await action();
        assert.ok(answer.status >= 400, `fault must fail the request: ${answer.status}`);
        if (backend !== "sqlite") {
            assert.equal(answer.status, 503);
            assert.deepEqual(answer.body, { error: "temporarily_unavailable" });
        }
    } finally {
        await sql(server, `DROP TRIGGER ${name}${backend === "postgresql" ? ` ON ${table}` : ""}`);
        if (backend === "postgresql") await sql(server, `DROP FUNCTION ${name}()`);
    }
}

async function fixture(t) {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0", DATABASE_MAX_CONNS: "16" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "db06-owner");
    return { server, recorder, owner };
}
const folder = (owner, name) => owner.ok("POST", "/api/folders", { name: encrypted(name) });
const item = (owner, name, extra) => owner.ok("POST", "/api/ciphers", login(name, extra));
const revision = (owner) => owner.ok("GET", "/api/accounts/revision-date");
const ownItems = async (owner) => (await sync(owner)).ciphers;
const current = (owner, id) => owner.ok("GET", `/api/ciphers/${id}`);

// Tests the client-visible optimistic conflict contract, including the former two-second
// tolerance and millisecond truncation performed by clients.
test("DB-06 two edits with one revision have exactly one winner", local, async (t) => {
    const { owner } = await fixture(t);
    const first = await folder(owner, "first");
    const second = await folder(owner, "second");
    const cipher = await item(owner, "original");
    const request = (n) => owner.call("PUT", `/api/ciphers/${cipher.id}`, login(`edit ${n}`, {
        folderId: [first.id, second.id][n], favorite: n === 0,
        lastKnownRevisionDate: new Date(cipher.revisionDate).toISOString(),
    }));
    const results = await Promise.all([request(0), request(1)]);
    assert.deepEqual(results.map((r) => r.status).sort(), [200, 400]);
    const winner = results.findIndex((r) => r.status === 200);
    const saved = await current(owner, cipher.id);
    assert.equal(saved.name, encrypted(`edit ${winner}`));
    assert.equal(saved.folderId, [first.id, second.id][winner]);
    assert.equal(saved.favorite, winner === 0);
    assert.ok(new Date(saved.revisionDate).getTime() > new Date(cipher.revisionDate).getTime());
    assert.match(results.find((r) => r.status === 400).body.message, /out of date/);
    // A fresh client can write again, even when its timestamp is truncated to milliseconds.
    assert.equal((await owner.call("PUT", `/api/ciphers/${cipher.id}`, login("fresh", {
        lastKnownRevisionDate: new Date(saved.revisionDate).toISOString(),
    }))).status, 200);
});

test("DB-06 compound create and edit roll back all companions", local, async (t) => {
    const { owner, server } = await fixture(t);
    const user = (await sync(owner)).profile.id;
    const oldFolder = await folder(owner, "old");
    const newFolder = await folder(owner, "new");
    let before = await revision(owner);
    await rejecting(server, "favorites", "INSERT", "user_uuid", user, () => owner.call("POST", "/api/ciphers", login("failed create", {
        folderId: newFolder.id, favorite: true,
    })));
    assert.equal((await ownItems(owner)).length, 0);
    assert.equal(await revision(owner), before);
    const cipher = await item(owner, "before", { folderId: oldFolder.id });
    const attachment = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("old attachment"), fileSize: 10, key: encrypted("old key"),
    });
    before = await revision(owner);
    const saved = await current(owner, cipher.id);
    const edit = () => owner.call("PUT", `/api/ciphers/${cipher.id}`, login("after", {
        folderId: newFolder.id, favorite: true, lastKnownRevisionDate: saved.revisionDate,
        attachments2: { [attachment.attachmentId]: { fileName: encrypted("new attachment"), key: encrypted("new key") } },
    }));
    for (const [table, column, value] of [
        ["attachments", "id", attachment.attachmentId],
        ["folders_ciphers", "cipher_uuid", cipher.id],
        ["favorites", "cipher_uuid", cipher.id],
    ]) {
        await rejecting(server, table, "INSERT", column, value, edit);
        assert.deepEqual(await current(owner, cipher.id), saved);
        assert.equal(await revision(owner), before);
    }
    assert.equal((await edit()).status, 200);
    const edited = await current(owner, cipher.id);
    assert.equal(edited.name, encrypted("after"));
    assert.equal(edited.folderId, newFolder.id);
    assert.equal(edited.favorite, true);
    assert.equal(edited.attachments[0].fileName, encrypted("new attachment"));
    assert.equal(edited.attachments[0].key, encrypted("new key"));
    const finalRevision = await revision(owner);
    await rejecting(server, "folders", "DELETE", "uuid", newFolder.id,
        () => owner.call("DELETE", `/api/folders/${newFolder.id}`));
    assert.deepEqual(await current(owner, cipher.id), edited);
    assert.equal(await revision(owner), finalRevision);
    await rejecting(server, "attachments", "DELETE", "id", attachment.attachmentId,
        () => owner.call("DELETE", `/api/ciphers/${cipher.id}/attachment/${attachment.attachmentId}`));
    assert.deepEqual(await current(owner, cipher.id), edited);
    const pending = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("pending"), fileSize: 10, key: encrypted("pending key"),
    });
    const reserved = await current(owner, cipher.id);
    await rejecting(server, "attachments", "INSERT", "id", pending.attachmentId,
        () => owner.upload(`/api${pending.url}`, encrypted("pending"), fileContent));
    assert.deepEqual(await current(owner, cipher.id), reserved);
});

test("DB-06 personal and organization imports and sharing are all or nothing", local, async (t) => {
    const { owner, server } = await fixture(t);
    const personal = importData(2);
    personal.ciphers[1].name = encrypted(randomUUID());
    personal.folders = [{ name: encrypted("imported folder") }];
    personal.folderRelationships = [{ key: 0, value: 0 }, { key: 1, value: 0 }];
    const before = await revision(owner);
    await rejecting(server, "ciphers", "INSERT", "name", personal.ciphers[1].name,
        () => owner.call("POST", "/api/ciphers/import", personal));
    assert.deepEqual(await ownItems(owner), []);
    assert.deepEqual((await sync(owner)).folders, []);
    assert.equal(await revision(owner), before);
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const orgData = { ...importData(2), collections: [{ name: encrypted("new collection") }],
        collectionRelationships: [{ key: 0, value: 0 }, { key: 1, value: 0 }] };
    orgData.ciphers[1].name = encrypted(randomUUID());
    await rejecting(server, "ciphers", "INSERT", "name", orgData.ciphers[1].name,
        () => owner.call("POST", `/api/ciphers/import-organization?organizationId=${org}`, orgData));
    assert.deepEqual(await ownItems(owner), []);
    assert.deepEqual(await collectionsOf(owner, org), [collection]);
    const items = await Promise.all([item(owner, "share one"), item(owner, "share two")]);
    const share = () => owner.call("PUT", "/api/ciphers/share", {
        ciphers: items.map((c) => login("shared", { id: c.id, organizationId: org, lastKnownRevisionDate: c.revisionDate })),
        collectionIds: [collection],
    });
    // Fail the second write after the first item was changed.
    const last = items[1].id;
    await rejecting(server, "ciphers_collections", "INSERT", "cipher_uuid", last, share);
    for (const cipher of items) assert.deepEqual(await current(owner, cipher.id), cipher);
    assert.equal((await share()).status, 200);
});

test("DB-06 bulk deletion restoration archive and moves roll back together", local, async (t) => {
    const { owner, server } = await fixture(t);
    const folders = [await folder(owner, "a"), await folder(owner, "b")];
    const items = [await item(owner, "a", { folderId: folders[0].id, favorite: true }),
        await item(owner, "b", { folderId: folders[0].id, favorite: true })];
    const ids = items.map((i) => i.id).sort();
    const last = ids.at(-1);
    const state = async () => Promise.all(ids.map((id) => current(owner, id)));
    for (const [method, path, table, op, column, body] of [
        ["PUT", "/api/ciphers/delete", "ciphers", "INSERT", "uuid", { ids }],
        ["PUT", "/api/ciphers/archive", "archives", "INSERT", "cipher_uuid", { ids }],
        ["POST", "/api/ciphers/move", "folders_ciphers", "INSERT", "cipher_uuid", { ids, folderId: folders[1].id }],
        ["DELETE", "/api/ciphers", "ciphers", "DELETE", "uuid", { ids }],
    ]) {
        const before = await state();
        const rev = await revision(owner);
        await rejecting(server, table, op, column, last, () => owner.call(method, path, body));
        assert.deepEqual(await state(), before);
        assert.equal(await revision(owner), rev);
    }
    await owner.ok("PUT", "/api/ciphers/delete", { ids });
    const trashed = await state();
    await rejecting(server, "ciphers", "INSERT", "uuid", last, () => owner.call("PUT", "/api/ciphers/restore", { ids }));
    assert.deepEqual(await state(), trashed);
    // An invalid member of a bulk request may not leave an earlier member changed.
    const missing = randomUUID();
    assert.ok((await owner.call("PUT", "/api/ciphers/restore", { ids: [ids[0], missing] })).status >= 400);
    assert.deepEqual(await state(), trashed);
});

test("DB-06 Send use is at most once and owner edits preserve access counts", local, async (t) => {
    const { owner, recorder, server } = await fixture(t);
    const token = async (send) => {
        const response = await recorder.call("recipient", "POST", "/identity/connect/token", {
            form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: send.accessId },
        });
        assert.equal(response.status, 200);
        return response.body.access_token;
    };
    const send = await owner.ok("POST", "/api/sends", sendData(recorder, { maxAccessCount: 1 }));
    const outsider = await signUp(recorder, "db06-send-outsider");
    assert.equal((await outsider.call("PUT", `/api/sends/${send.id}`, sendData(recorder))).status, 404);
    const accessToken = await token(send);
    const access = () => recorder.call("recipient", "POST", "/api/sends/access", { token: accessToken });
    const results = await Promise.all(Array.from({ length: 12 }, access));
    assert.equal(results.filter((r) => r.status === 200).length, 1);
    assert.ok(results.every((r) => [200, 404].includes(r.status)));
    assert.equal((await owner.ok("GET", `/api/sends/${send.id}`)).accessCount, 1);
    const fileRecord = await owner.ok("POST", "/api/sends/file/v2", { ...fileSendData(recorder), maxAccessCount: 1 });
    assert.equal((await owner.upload(`/api${fileRecord.url}`, encrypted("file"), fileContent)).status, 200);
    const file = fileRecord.sendResponse;
    const fileToken = await token(file);
    const grants = await Promise.all(Array.from({ length: 12 }, () => recorder.call("recipient", "POST",
        `/api/sends/access/file/${file.file.id}`, { token: fileToken })));
    assert.equal(grants.filter((r) => r.status === 200).length, 1);
    assert.ok(grants.every((r) => [200, 404].includes(r.status)));
    assert.equal((await owner.ok("GET", `/api/sends/${file.id}`)).accessCount, 1);
    const unlimited = await owner.ok("POST", "/api/sends", sendData(recorder));
    const unlimitedToken = await token(unlimited);
    const requests = Array.from({ length: 20 }, (_, i) => i % 2 === 0
        ? recorder.call("recipient", "POST", "/api/sends/access", { token: unlimitedToken })
        : owner.call("PUT", `/api/sends/${unlimited.id}`, sendData(recorder, { name: encrypted(`edit ${i}`) })));
    assert.ok((await Promise.all(requests)).every((r) => r.status === 200));
    assert.equal((await owner.ok("GET", `/api/sends/${unlimited.id}`)).accessCount, 10);
    const before = await owner.ok("GET", `/api/sends/${unlimited.id}`);
    await rejecting(server, "sends", "DELETE", "uuid", unlimited.id, () => owner.call("DELETE", `/api/sends/${unlimited.id}`));
    assert.deepEqual(await owner.ok("GET", `/api/sends/${unlimited.id}`), before);
    const deletion = await Promise.all([
        owner.call("DELETE", `/api/sends/${unlimited.id}`),
        ...Array.from({ length: 4 }, () => owner.call("PUT", `/api/sends/${unlimited.id}`, sendData(recorder))),
    ]);
    assert.equal(deletion[0].status, 200);
    assert.ok(deletion.slice(1).every((r) => [200, 404].includes(r.status)));
    assert.equal((await owner.call("GET", `/api/sends/${unlimited.id}`)).status, 404);
});

test("DB-06 revocation and deletion fence later edits", local, async (t) => {
    const { owner, recorder, server } = await fixture(t);
    const member = await signUp(recorder, "db06-member");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const shared = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("shared", { organizationId: org }), collectionIds: [collection],
    });
    await owner.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`);
    const edits = await Promise.all(Array.from({ length: 4 }, () => member.call("PUT", `/api/ciphers/${shared.id}`,
        login("revoked edit", { organizationId: org, lastKnownRevisionDate: shared.revisionDate }))));
    assert.ok(edits.every((r) => r.status === 400));
    assert.equal((await current(owner, shared.id)).name, shared.name);
    const trashed = await item(owner, "trash race");
    await owner.ok("PUT", `/api/ciphers/${trashed.id}/delete`);
    assert.equal((await owner.call("PUT", `/api/ciphers/${trashed.id}`, login("edit trashed"))).status, 400);
    assert.equal((await current(owner, trashed.id)).name, trashed.name);
    const folderRace = await folder(owner, "delete folder race");
    const folderResults = await Promise.all([
        owner.call("DELETE", `/api/folders/${folderRace.id}`),
        ...Array.from({ length: 4 }, () => owner.call("PUT", `/api/folders/${folderRace.id}`, { name: encrypted("racing folder") })),
    ]);
    assert.equal(folderResults[0].status, 200);
    assert.ok(folderResults.slice(1).every((r) => [200, 400].includes(r.status)));
    assert.ok(!(await sync(owner)).folders.some((f) => f.id === folderRace.id));
    const cipher = await item(owner, "delete race");
    const results = await Promise.all([
        owner.call("DELETE", `/api/ciphers/${cipher.id}`),
        ...Array.from({ length: 4 }, () => owner.call("PUT", `/api/ciphers/${cipher.id}`, login("racing edit"))),
    ]);
    assert.equal(results[0].status, 200);
    assert.ok(results.slice(1).every((r) => [200, 400].includes(r.status)), JSON.stringify(results));
    assert.ok(!(await ownItems(owner)).some((c) => c.id === cipher.id));
    if (backend === "postgresql") assert.deepEqual(await sql(server, `SELECT count(*) FROM pg_stat_activity
        WHERE datname = current_database() AND state LIKE 'idle in transaction%'`), ["0"]);
    await item(owner, "recovery after concurrent deletion");
});

test("DB-06 logical cipher revisions advance during bursts and future collection hints stay newer", local, async (t) => {
    const { owner, server, recorder } = await fixture(t);
    let cipher = await item(owner, "burst");
    for (let i = 0; i < 40; i++) {
        const updated = await owner.ok("PUT", `/api/ciphers/${cipher.id}`, login(`burst ${i}`, {
            lastKnownRevisionDate: new Date(cipher.revisionDate).toISOString(),
        }));
        assert.ok(Date.parse(updated.revisionDate) > Date.parse(cipher.revisionDate));
        cipher = updated;
    }
    // Wait outside the request/transaction; a caught-up wall clock replaces the logical step.
    const { setTimeout: delay } = await import("node:timers/promises");
    await delay(Math.max(0, Date.parse(cipher.revisionDate) - Date.now()) + 25);
    const began = Date.now();
    cipher = await owner.ok("PUT", `/api/ciphers/${cipher.id}`, login("wall clock again", { lastKnownRevisionDate: cipher.revisionDate }));
    assert.ok(Date.parse(cipher.revisionDate) >= began);
    assert.ok(Date.parse(cipher.revisionDate) <= Date.now());
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const observer = recorder.device(owner.account, "clock-observer");
    await observer.login();
    const hub = await observer.hub(t);
    const future = new Date(Date.now() + 86_400_000).toISOString().slice(0, -1).replace("T", " ");
    await sql(server, `UPDATE ciphers SET updated_at = '${future}' WHERE uuid = '${cipher.id}'`);
    cipher = await current(owner, cipher.id);
    const shared = await owner.ok("PUT", `/api/ciphers/${cipher.id}/share`, {
        cipher: login("skew is accepted", { organizationId: org, lastKnownRevisionDate: cipher.revisionDate }),
        collectionIds: [collection],
    });
    assert.ok(Date.parse(shared.revisionDate) > Date.parse(cipher.revisionDate));
    const messages = await hub.through((m) => m[4]?.[0]?.Type === 0 && m[4][0].Payload.Id === cipher.id);
    const event = messages.at(-1)[4][0];
    assert.ok(Date.parse(event.Payload.RevisionDate) > Date.parse(shared.revisionDate), "collection hint advances a client-visible millisecond");
    const warnings = server.log.split("\n").filter((line) => line.includes("Cipher revision exceeds the local clock"));
    assert.equal(warnings.length, 1);
    assert.match(warnings[0], /revision_lead_total=1/);
    assert.ok(!warnings[0].includes(cipher.id));
    assert.ok(!warnings[0].includes(owner.account.email));
});

test("DB-06 partial updates and attachment deletion require current access", local, async (t) => {
    const { owner, recorder } = await fixture(t);
    const member = await signUp(recorder, "partial-member");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [member]);
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("protected metadata", { organizationId: org }), collectionIds: [collection],
    });
    const attachment = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("protected file"), fileSize: 10, key: encrypted("key"),
    });
    await member.ok("PUT", `/api/ciphers/${cipher.id}/partial`, { folderId: null, favorite: true });
    await owner.ok("PUT", `/api/organizations/${org}/users/${membership}/revoke`);
    assert.equal((await member.call("PUT", `/api/ciphers/${cipher.id}/partial`, { folderId: null, favorite: false })).status, 400);
    assert.equal((await member.call("DELETE", `/api/ciphers/${cipher.id}/attachment/${attachment.attachmentId}`)).status, 400);
    assert.equal((await member.call("PUT", "/api/ciphers/delete", { ids: [cipher.id] })).status, 400);
    const saved = await current(owner, cipher.id);
    assert.equal(saved.name, cipher.name);
    assert.equal(saved.attachments.length, 1);
    await owner.ok("PUT", `/api/organizations/${org}/users/${membership}/restore`);
    assert.equal((await current(member, cipher.id)).favorite, true);
    const memberRevision = await revision(member);
    await owner.ok("PUT", "/api/ciphers/delete", { ids: [cipher.id] });
    assert.ok(await revision(member) > memberRevision, "mixed-scope prelocks include organization recipients");
    await owner.ok("PUT", "/api/ciphers/restore", { ids: [cipher.id] });
});

test("DB-06 trash metadata sharing reservation and bulk move retain standalone behavior", local, async (t) => {
    const { owner, recorder } = await fixture(t);
    const stranger = await signUp(recorder, "trash-stranger");
    const target = await folder(owner, "trash destination");
    const cipher = await item(owner, "trash metadata");
    await owner.ok("PUT", `/api/ciphers/${cipher.id}/delete`);
    await owner.ok("PUT", `/api/ciphers/${cipher.id}/partial`, { folderId: target.id, favorite: true });
    await owner.ok("POST", "/api/ciphers/move", { ids: [cipher.id], folderId: null });
    const reserved = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("trash file"), fileSize: fileContent.length, key: encrypted("key"),
    });
    assert.equal((await owner.upload(`/api${reserved.url}`, encrypted("trash file"), fileContent)).status, 200);
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    await owner.ok("PUT", `/api/ciphers/${cipher.id}/share`, {
        cipher: login("shared trash", { organizationId: org, lastKnownRevisionDate: (await current(owner, cipher.id)).revisionDate }),
        collectionIds: [collection],
    });
    const bulk = await item(owner, "bulk trash");
    await owner.ok("PUT", `/api/ciphers/${bulk.id}/delete`);
    await owner.ok("PUT", "/api/ciphers/share", { ciphers: [login("shared bulk trash", {
        id: bulk.id, organizationId: org, lastKnownRevisionDate: (await current(owner, bulk.id)).revisionDate,
    })], collectionIds: [collection] });
    const denied = await stranger.call("PUT", `/api/ciphers/${cipher.id}`, login("unauthorized", { organizationId: org }));
    assert.equal(denied.status, 400);
    assert.ok(!denied.body.message.toLowerCase().includes("deleted"), "access is checked before trash status");
    assert.ok((await current(owner, cipher.id)).deletedDate);
});

test("DB-06 personal purge removes attachment bytes after its row commit", local, async (t) => {
    const { owner, server } = await fixture(t);
    const cipher = await item(owner, "purge bytes");
    const reserved = await owner.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
        fileName: encrypted("personal file"), fileSize: fileContent.length, key: encrypted("key"),
    });
    assert.equal((await owner.upload(`/api${reserved.url}`, encrypted("personal file"), fileContent)).status, 200);
    const { readFile } = await import("node:fs/promises");
    const { join: pathJoin } = await import("node:path");
    const path = pathJoin(server.dataFolder, "attachments", cipher.id, reserved.attachmentId);
    assert.equal(await readFile(path, "utf8"), fileContent);
    const { PASSWORD_HASH } = await import("./lib.mjs");
    await owner.ok("POST", "/api/ciphers/purge", { masterPasswordHash: PASSWORD_HASH });
    assert.equal((await ownItems(owner)).length, 0);
    await assert.rejects(readFile(path), { code: "ENOENT" });
});


test("DB-06 bulk share requires personal ownership and a current item revision", local, async (t) => {
    const { owner } = await fixture(t);
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const shared = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("already organization owned", { organizationId: org }), collectionIds: [collection],
    });
    const share = (cipher, date) => owner.call("PUT", "/api/ciphers/share", {
        ciphers: [login("must not overwrite", { id: cipher.id, organizationId: org, lastKnownRevisionDate: date })],
        collectionIds: [collection],
    });
    assert.equal((await share(shared, shared.revisionDate)).status, 400);
    assert.deepEqual(await current(owner, shared.id), shared);
    const personal = await item(owner, "personal original");
    const edited = await owner.ok("PUT", `/api/ciphers/${personal.id}`, login("newer", { lastKnownRevisionDate: personal.revisionDate }));
    assert.equal((await share(edited, personal.revisionDate)).status, 400);
    assert.deepEqual(await current(owner, edited.id), edited);
    assert.equal((await share(edited, edited.revisionDate)).status, 200);
});

test("DB-06 bulk collection access updates roll back all grants on a later failure", local, async (t) => {
    const { owner, recorder, server } = await fixture(t);
    const member = await signUp(recorder, "grant-batch-member");
    const { id: org } = await createOrganization(owner);
    const [first] = await collectionsOf(owner, org);
    const { id: second } = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("second grant target"), externalId: null, groups: [], users: [],
    });
    const [membership] = await join(owner, org, [first, second], [member]);
    const body = { collectionIds: [first, second], groups: [], users: [
        { id: membership, readOnly: true, hidePasswords: true, manage: false },
    ] };
    const route = `/api/organizations/${org}/collections/bulk-access`;
    const before = await Promise.all([first, second].map((id) => owner.ok("GET", `/api/organizations/${org}/collections/${id}/details`)));
    const userRevision = await revision(member);
    await rejecting(server, "users_collections", "INSERT", "collection_uuid", second,
        () => owner.call("POST", route, body));
    const after = await Promise.all([first, second].map((id) => owner.ok("GET", `/api/organizations/${org}/collections/${id}/details`)));
    assert.deepEqual(after, before);
    assert.equal(await revision(member), userRevision);
    await owner.ok("POST", route, body);
    const changed = await Promise.all([first, second].map((id) => owner.ok("GET", `/api/organizations/${org}/collections/${id}/details`)));
    for (const item of changed) {
        const grant = item.users.find((u) => u.id === membership);
        assert.equal(grant.readOnly, true);
        assert.equal(grant.hidePasswords, true);
    }
});

test("DB-06 bulk assignment cannot link a cipher to another organization", local, async (t) => {
    const { owner } = await fixture(t);
    const { id: first } = await createOrganization(owner);
    const [source] = await collectionsOf(owner, first);
    const { id: second } = await createOrganization(owner);
    const [destination] = await collectionsOf(owner, second);
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: login("organization boundary", { organizationId: first }), collectionIds: [source],
    });
    const result = await owner.call("POST", "/api/ciphers/bulk-collections", {
        organizationId: second, cipherIds: [cipher.id], collectionIds: [destination], removeCollections: false,
    });
    assert.ok(result.status >= 400);
    const current = await owner.ok("GET", `/api/ciphers/${cipher.id}`);
    assert.equal(current.organizationId, first);
    assert.deepEqual(current.collectionIds, [source]);
});

test("DB-08 InnoDB disjoint member edits do not prelock unrelated accounts", {
    skip: (EXTERNAL_URL || backend !== "mysql") && "needs an isolated InnoDB server",
}, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0", ORG_GROUPS_ENABLED: "true" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "db08-innodb-owner");
    const secondAdmin = await signUp(recorder, "db08-innodb-admin");
    const firstTarget = await signUp(recorder, "db08-innodb-first");
    const secondTarget = await signUp(recorder, "db08-innodb-second");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [adminMember, firstMember, secondMember] = await join(owner, org, [], [secondAdmin, firstTarget, secondTarget]);
    const edit = (actor, member, type = 2, collections = []) => actor.call("PUT", `/api/organizations/${org}/users/${member}`,
        { type, collections, groups: [], permissions: {} });
    assert.equal((await edit(owner, adminMember, 1)).status, 200);
    const firstBefore = await revision(firstTarget);
    const secondBefore = await revision(secondTarget);
    const actorBefore = await revision(secondAdmin);
    const firstId = (await sync(firstTarget)).profile.id;
    const secondId = (await sync(secondTarget)).profile.id;
    let first;
    await withRowLock(`SELECT uuid FROM users WHERE uuid='${firstId}' FOR UPDATE`, async () => {
        first = edit(owner, firstMember, 2, [{ id: collection }]);
        await Promise.race([
            until("first member edit waits on its target account", async () => {
                const [count] = await sql(server, "SELECT COUNT(*) FROM information_schema.PROCESSLIST " +
                    "WHERE ID <> CONNECTION_ID() AND INFO LIKE 'SELECT uuid FROM users%FOR UPDATE'");
                return Number(count) > 0;
            }, 5_000),
            first.then(({ status }) => { throw new Error(`first edit passed the held user row: ${status}`); }),
        ]);
        const other = edit(secondAdmin, secondMember, 2, [{ id: collection }]);
        const response = await Promise.race([other, delay(3_500, null, { ref: false })]);
        if (!response) {
            const locks = await admin(`SELECT r.OBJECT_NAME, r.INDEX_NAME, r.LOCK_DATA, b.LOCK_DATA
                FROM performance_schema.data_lock_waits w
                JOIN performance_schema.data_locks r ON r.ENGINE_LOCK_ID=w.REQUESTING_ENGINE_LOCK_ID
                JOIN performance_schema.data_locks b ON b.ENGINE_LOCK_ID=w.BLOCKING_ENGINE_LOCK_ID;
`);
            assert.fail(`disjoint edit waited for a row lock: ${locks.join(", ")}`);
        }
        assert.equal(response.status, 200, JSON.stringify(response.body));
        assert.deepEqual(await sql(server, `SELECT user_uuid FROM users_collections WHERE collection_uuid='${collection}'
            AND user_uuid IN ('${firstId}', '${secondId}')`), [secondId]);
        assert.ok(await revision(secondTarget) > secondBefore);
    });
    assert.equal((await first).status, 200);
    assert.ok(await revision(firstTarget) > firstBefore);
    assert.equal(await revision(secondAdmin), actorBefore);
    assert.deepEqual(await sql(server, `SELECT COUNT(*) FROM users_collections WHERE collection_uuid='${collection}'
        AND user_uuid IN ('${firstId}', '${secondId}')`), ["2"]);
});
