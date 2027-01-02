// The rotation of the account key, as docs/ha/DB-05-atomic-key-rotation.md describes it: all or nothing, wherever it is
// interrupted and whoever else writes at the same time. The client of vault-client.mjs decrypts everything for real to
// find out which key it is under.

import assert from "node:assert/strict";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { before, describe, test } from "node:test";

import { startRelay } from "./bus-01-relay.mjs";
import { pushSkip } from "./bus-01-scenario.mjs";
import { refusal } from "./bus-04-scenario.mjs";
import { admin, sql, withRowLock } from "./database.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, until } from "./lib.mjs";
import { MailSink } from "./mail.mjs";
import { MysqlProxy } from "./mysql-proxy.mjs";
import { PostgresProxy } from "./pg-proxy.mjs";
import { Vault, newKey } from "./vault-client.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
const BACKEND = DATABASE_URL ? new URL(DATABASE_URL).protocol.slice(0, -1) : "sqlite";
const Proxy = { postgresql: PostgresProxy, mysql: MysqlProxy }[BACKEND];
const needsPostgres = { skip: BACKEND !== "postgresql" && "needs PostgreSQL" };
const ownServer = { skip: EXTERNAL_URL && "needs a server of its own" };

const ORIGIN = "http://localhost";
const FOLDER_UPDATED = 8;
const LOG_OUT = 11;
const AUTH_RESPONSE = 16;
const KEY_ROTATION = 1;

// With a proxy in front of a database server. `settings` adds to the configuration.
async function start(t, settings = {}) {
    const proxy = await Proxy?.start(DATABASE_URL);
    const env = {
        JOB_POLL_INTERVAL_MS: "0",
        // Passkeys need a domain that isn't an IP address
        DOMAIN: ORIGIN,
        // The fewest that it takes: there are several logins at each step
        PASSWORD_ITERATIONS: "100000",
        ...(proxy && { DATABASE_URL: proxy.url, ...proxy.env }),
        ...settings,
    };
    const server = await Server.start(env).catch(async (error) => {
        await proxy?.stop();
        // Without most of the log that it has, which the test runner can take minutes to report
        throw new Error(error.message.slice(-1800));
    });
    t.after(() => server.stop().finally(() => proxy?.stop()));
    return { server, proxy, recorder: new Recorder(server), restart: (more) => server.restart({ ...env, ...more }) };
}

// Makes one write to the database fail, each row counts. Returns a function that sets which, or -1 for none, and returns
// whether the one from before has failed, if that is known. Only that one does: the counter keeps its value when the
// statement is undone. On MySQL it is a variable of the connection, which starts again for each `run`.
const COUNTED = [
    "users", "devices", "folders", "ciphers", "attachments", "sends", "emergency_access", "users_organizations",
    "webauthn_credentials", "user_signature_key_pairs",
];
const EVENTS = ["INSERT", "UPDATE"];

async function countWrites(t, server) {
    const names = COUNTED.flatMap((table) => EVENTS.map((event) => [table, event, `db05_${table}_${event}`.toLowerCase()]));
    if (BACKEND === "sqlite") {
        const database = new DatabaseSync(join(server.dataFolder, "db.sqlite3"), { timeout: 5_000 });
        t.after(() => database.close());
        database.exec("CREATE TABLE db05_fault (n INTEGER NOT NULL, target INTEGER NOT NULL)");
        database.exec("INSERT INTO db05_fault VALUES (0, -1)");
        for (const [table, event, name] of names) {
            database.exec(`CREATE TRIGGER ${name} BEFORE ${event} ON ${table} BEGIN
                UPDATE db05_fault SET n = n + 1;
                SELECT RAISE(FAIL, 'interrupted by the test') FROM db05_fault WHERE n = target;
            END`);
        }
        return async (target) => {
            const { failed } = database.prepare("SELECT target > 0 AND n >= target AS failed FROM db05_fault").get();
            database.exec(`UPDATE db05_fault SET n = 0, target = ${target}`);
            return Boolean(failed);
        };
    }
    const create = names.map(([table, event, name]) => `CREATE TRIGGER ${name} BEFORE ${event} ON ${table} FOR EACH ROW BEGIN
        SELECT IF(@db05_run <=> run, @db05_n + 1, 1), run INTO @db05_n, @db05_run FROM db05_fault;
        IF (SELECT @db05_n = target FROM db05_fault) THEN
            SIGNAL SQLSTATE '70100' SET MESSAGE_TEXT = 'interrupted by the test';
        END IF;
    END//`);
    t.after(() => admin(`${names.map(([, , name]) => `DROP TRIGGER IF EXISTS ${name};`).join("\n")}\nDROP TABLE IF EXISTS db05_fault;\n`));
    await admin(`CREATE TABLE db05_fault (run INTEGER NOT NULL, target INTEGER NOT NULL);
        INSERT INTO db05_fault VALUES (0, -1);
        DELIMITER //\n${create.join("\n")}\nDELIMITER ;\n`);
    return async (target) => void (await sql(server, `UPDATE db05_fault SET run = run + 1, target = ${target}`));
}

// The ways to interrupt a request on this database
const CUT = "the connection is lost at";
const STATEMENT_FAILS = "the database refuses";
const WRITE_FAILS = "the write fails at";
const WAYS = { postgresql: [CUT, STATEMENT_FAILS], mysql: [CUT, WRITE_FAILS], sqlite: [WRITE_FAILS] }[BACKEND];

// Returns a function that interrupts the next request at the step `i`. What that returns takes the fault away again, and
// returns the statement where it happened, if that is known.
async function faults(t, { server, proxy }, way) {
    if (way === WRITE_FAILS) {
        const failAt = await countWrites(t, server);
        return async (i) => {
            await failAt(i + 1);
            return async () => (await failAt(-1)) && "a write";
        };
    }
    return async (i) => {
        const fault = proxy.interrupt(way === CUT ? "cut" : "fail", STATEMENT, { skip: i });
        return async () => {
            proxy.clear();
            return fault.at;
        };
    };
}

// The push relay, where the server trusts its certificate
const pushRelay = async (t) => (pushSkip ? undefined : startRelay(t));

// What other sessions hear about the account, over a socket and by push
async function listeners(t, vault, relay) {
    const other = await vault.session("other");
    const phone = vault.recorder.device(vault.device.account, "phone");
    assert.equal((await phone.login(vault.masterPasswordHash, "0")).status, 200);
    if (relay) await phone.ok("PUT", `/api/devices/identifier/${phone.id}/token`, { pushToken: `synthetic ${vault.email}` });
    const hub = await other.hub(t);
    const { data } = await other.ok("GET", "/api/folders");
    const [{ id, name }] = data;
    if (!relay) t.diagnostic(`without push: ${pushSkip}`);
    const pushed = () => (relay ? relay.submissions : [])
        .filter(({ body }) => body.userId === vault.id)
        .map(({ body }) => body.type);
    let seen = 0;
    return {
        other,
        phone,
        hub,
        // The events since the last call, without the one that proves that there are no more
        async since() {
            await other.ok("PUT", `/api/folders/${id}`, { name });
            const events = (await hub.through((m) => m[4]?.[0].Type === FOLDER_UPDATED)).slice(0, -1).map((m) => m[4]?.[0]);
            if (relay) await until("the relay has the last push", () => pushed().slice(seen).includes(FOLDER_UPDATED));
            const pushes = pushed().slice(seen).filter((type) => type !== FOLDER_UPDATED);
            seen = pushed().length;
            return { sockets: events.map(({ Type }) => Type), pushes };
        },
        // What was pushed since then, without a wait for more
        unheardPushes: () => pushed().slice(seen),
        async pushedLogOut() {
            if (relay) await until("the relay has the logout", () => pushed().slice(seen).includes(LOG_OUT));
            seen = pushed().length;
        },
    };
}

const SILENCE = { sockets: [], pushes: [] };
const UNAVAILABLE = { error: "temporarily_unavailable" };
const COMMIT = /^COMMIT/;
// Other than what a new connection starts with, as the pool replaces one that is lost in the background, and how the pool
// finds out that one is lost. After the commit the server looks for a device to push to, and if that fails it pushes
// nothing. The rotation is stored by then, so that isn't an interruption of it.
const STATEMENT = /^(?!SET (?!TRANSACTION)|SELECT 1$|SELECT COUNT\(\*\) FROM .devices. .*push_token)/;

const ROTATIONS = {
    "with a new password": { prepare: (vault) => vault.passwordRotation(), access: 401, refresh: 400 },
    "that upgrades to v2": { prepare: (vault) => vault.keyRotation(), access: 200, refresh: 200, reason: KEY_ROTATION },
    "of a v2 account": { isV2: true, prepare: (vault) => vault.keyRotation(), access: 200, refresh: 400 },
};

async function succeed(rotation) {
    const { status, body } = await rotation.send();
    assert.equal(status, 200, JSON.stringify(body));
    rotation.done();
}

// The account after a rotation: the same content under the new key
const rotated = (previous, { userKey, password }) => ({ ...previous, password, userKey: userKey.toString("hex") });

async function expectLogOut(session, { access, refresh, reason }) {
    const [{ Payload, Type }] = (await session.hub.next())[4];
    assert.equal(Type, LOG_OUT);
    assert.equal(Payload.Reason ?? undefined, reason);
    await session.pushedLogOut();
    assert.equal((await session.other.call("GET", "/api/accounts/profile")).status, access);
    assert.equal((await session.phone.refresh()).status, refresh);
}

// Creates the tables, as servers that start together on an empty database run the same migrations and fail
before(async () => {
    if (Proxy && !EXTERNAL_URL) await (await Server.start()).stop();
});

// The triggers that count writes are for the whole database, so on a shared one only one of these can run at a time.
describe("a key rotation that is interrupted", { ...ownServer, concurrency: BACKEND === "mysql" ? false : 4 }, () => {
    for (const [kind, { isV2, prepare, ...afterwards }] of Object.entries(ROTATIONS)) {
        for (const way of WAYS) {
            test(`${kind}: ${way} each step`, async (t) => {
                const relay = await pushRelay(t);
                const service = await start(t, relay?.config("origin"));
                const interrupt = await faults(t, service, way);
                const vault = await Vault.create(service.recorder, "interrupted");
                if (isV2) {
                    await succeed(await vault.keyRotation());
                    assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
                }
                const session = await listeners(t, vault, relay);
                const previous = await vault.snapshot();
                await session.since();
                const rotation = await prepare(vault);

                let steps = 0;
                let began = BACKEND === "sqlite" || way === WRITE_FAILS;
                for (let i = 0; ; i++) {
                    const fault = await interrupt(i);
                    const answer = await rotation.send();
                    const at = await fault();
                    if (answer.status === 200) {
                        assert.ok(!at, `it was answered as if nothing had happened at ${at}`);
                        break;
                    }
                    const step = `step ${i}${at ? `, ${at.slice(0, 100)}` : ""}`;
                    began ||= /^BEGIN/.test(at);
                    // The transaction has everything that is written
                    if (!began) continue;
                    steps++;
                    assert.deepEqual([answer.status, answer.body, answer.headers["retry-after"]], [503, UNAVAILABLE, "5"], step);
                    assert.deepEqual(await vault.snapshot([vault.password, rotation.password]), previous, step);
                    assert.equal((await vault.device.call("GET", "/api/accounts/profile")).status, 200, `the session at ${step}`);
                    assert.equal((await session.phone.refresh()).status, 200, `the refresh token at ${step}`);
                    assert.deepEqual(await session.since(), SILENCE, step);
                }
                // Each of these is a row: 2 folders, a contact, an organization, a passkey, 2 Sends, 3 items, 2 attachments, a
                // trusted device and the account, and the signature key pair or the refresh tokens. Around those are BEGIN,
                // what it reads, and COMMIT.
                assert.ok(steps >= (way === WRITE_FAILS ? 15 : 30), `only ${steps} steps were interrupted`);
                t.diagnostic(`${steps} steps`);

                // The last try went through, and only now is there something to hear
                rotation.done();
                assert.deepEqual(await vault.snapshot(), rotated(previous, rotation));
                await expectLogOut(session, afterwards);
            });
        }

        // Nobody knows then whether it is stored. It is, and the client finds out when it tries again.
        test(`${kind}: the answer to the commit is lost`, { skip: !Proxy && "SQLite has no connection to lose" }, async (t) => {
            const relay = await pushRelay(t);
            const { proxy, recorder } = await start(t, relay?.config("origin"));
            const vault = await Vault.create(recorder, "lost-commit");
            if (isV2) {
                await succeed(await vault.keyRotation());
                assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            }
            const session = await listeners(t, vault, relay);
            const previous = await vault.snapshot();
            await session.since();
            const rotation = await prepare(vault);

            const fault = proxy.interrupt("cut-after", COMMIT);
            const answer = await rotation.send();
            proxy.clear();
            assert.ok(fault.completed, "the database has committed");
            assert.deepEqual([answer.status, answer.body, answer.headers["retry-after"]], [503, UNAVAILABLE, "5"]);
            const { password } = vault;
            rotation.done();
            const stored = rotated(previous, rotation);
            assert.deepEqual(await vault.snapshot([password, rotation.password]), stored);
            assert.equal(session.hub.hasPendingFrame, false, "nobody was told about what may not have happened");
            assert.deepEqual(session.unheardPushes(), [], "nobody was sent a push either");

            const again = await rotation.send();
            // The session of the client itself ended with a new password. It logs in with that, and has the new key.
            assert.equal(again.status, afterwards.access);
            assert.deepEqual(await vault.snapshot(), stored);
            if (again.status === 200) await expectLogOut(session, afterwards);
        });

        test(`${kind}: the client sends the same request again`, async (t) => {
            const { recorder } = await start(t);
            const vault = await Vault.create(recorder, "repeated");
            if (isV2) {
                await succeed(await vault.keyRotation());
                assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            }
            const previous = await vault.snapshot();
            const rotation = await prepare(vault);
            const revision = async () => (await sql(recorder.server, `SELECT updated_at FROM users WHERE uuid = '${vault.id}'`))[0];
            await succeed(rotation);
            const stored = await revision();
            assert.equal((await rotation.send()).status, afterwards.access);
            assert.equal(await revision(), stored, "there was nothing left to write");
            assert.deepEqual(await vault.snapshot(), rotated(previous, rotation));
            if (afterwards.access !== 200) return;

            // What has been changed with the new key since then is no reason to refuse it, and stays
            const [{ id }] = (await vault.sync()).folders;
            await vault.device.ok("PUT", `/api/folders/${id}`, vault.folderData("renamed"));
            const changed = await vault.snapshot();
            assert.equal((await rotation.send()).status, 200);
            assert.deepEqual(await vault.snapshot(), changed);

            // With other keys of the account it isn't the same rotation
            const { wrappedAccountCryptographicState: keys, unlockData } = rotation.body;
            for (const [what, object, field, value] of [
                ["the verifying key", keys.signatureKeyPair, "verifyingKey", "another verifying key"],
                ["the signing key", keys.signatureKeyPair, "wrappedSigningKey", `${keys.signatureKeyPair.wrappedSigningKey.slice(0, -4)}AAAA`],
                ["the signed public key", keys.publicKeyEncryptionKeyPair, "signedPublicKey", "another"],
                ["the security state", keys.securityState, "securityState", "another state"],
                ["the security version", keys.securityState, "securityVersion", 3],
                ...(afterwards.reason ? [["the upgrade token", unlockData.v2UpgradeToken, "wrappedUserKey1", vault.sealed("another")]] : []),
            ]) {
                const before = object[field];
                object[field] = value;
                assert.equal((await rotation.send()).status, 409, what);
                object[field] = before;
            }
            assert.equal((await rotation.send()).status, 200);
            assert.deepEqual(await vault.snapshot(), changed);
        });
    }
});

// Each happens between what the client read and the rotation, or is wrong with the request itself
const PREPARED = {
    "the private key is as it was": [400, async (vault, _other, { body }) => {
        const { profile } = await vault.sync();
        body.accountKeys.userKeyEncryptedAccountPrivateKey = profile.privateKey;
    }],
    "an item is added": [400, (vault, other) => vault.addItem("added", {}, other)],
    "an item is changed": [409, async (vault, other) => {
        const { id } = await vault.itemNamed("plain item");
        await other.ok("PUT", `/api/ciphers/${id}`, vault.itemData("plain item", { favorite: true }));
    }],
    "a folder is added": [400, (vault, other) => vault.addFolder("added", other)],
    "a Send is added": [400, (vault, other) => vault.addSend("added", other)],
    "an attachment is added": [400, async (vault) => vault.addAttachment(await vault.itemNamed("plain item"))],
    "the account is upgraded": [400, async (vault, other) => succeed(await vault.keyRotation(other))],
    "another rotation is done": [409, async (vault, other) => succeed(await vault.keyRotation(other)), (vault) => vault.keyRotation()],
};

// What another session sends while the rotation is under way, encrypted with the key that it has
const CONCURRENT = {
    "adds an item": (vault, other) => () => other.call("POST", "/api/ciphers", vault.itemData("added")),
    "changes an item": async (vault, other) => {
        const { id } = await vault.itemNamed("plain item");
        return () => other.call("PUT", `/api/ciphers/${id}`, vault.itemData("plain item", { favorite: true }));
    },
    "moves an item to the trash": async (vault, other) => {
        const { id } = await vault.itemNamed("plain item");
        return () => other.call("PUT", `/api/ciphers/${id}/delete`);
    },
    "moves an item of its own and one of the organization to the trash": async (vault, other) => {
        const ids = [(await vault.addItem("item to delete")).id, (await vault.addSharedItem("shared item")).id];
        return () => other.call("PUT", "/api/ciphers/delete", { ids });
    },
    "restores an item": async (vault, other) => {
        const { id } = await vault.itemNamed("item in the trash");
        return () => other.call("PUT", `/api/ciphers/${id}/restore`);
    },
    "moves an item to another folder": async (vault, other) => {
        const { id } = await vault.itemNamed("plain item");
        return () => other.call("PUT", `/api/ciphers/${id}/partial`, { folderId: null, favorite: false });
    },
    "adds an attachment": async (vault, other) => {
        const { id } = await vault.itemNamed("item in the trash");
        const data = { key: vault.sealed(newKey()), fileName: vault.sealed("added.txt"), fileSize: 4 };
        return () => other.call("POST", `/api/ciphers/${id}/attachment/v2`, data);
    },
    "adds a folder": (vault, other) => () => other.call("POST", "/api/folders", vault.folderData("added")),
    "renames a folder": async (vault, other) => {
        const [{ id }] = (await vault.sync()).folders;
        return () => other.call("PUT", `/api/folders/${id}`, vault.folderData("renamed"));
    },
    "adds a Send": (vault, other) => () => other.call("POST", "/api/sends", vault.sendData("added")),
    "changes a Send": async (vault, other) => {
        const [{ id }] = (await vault.sync()).sends;
        return () => other.call("PUT", `/api/sends/${id}`, { id, ...vault.sendData("changed") });
    },
    "changes the profile": (vault, other) => () => other.call("PUT", "/api/accounts/profile", { name: "changed", culture: "en-US" }),
    "trusts its device again, with another key pair": (vault, other) => vault.trustAgain(other),
    "no longer trusts the device": (vault, other) => vault.untrust(other),
    "approves the login of another device": async (vault, other, t) => {
        const { userKey } = vault;
        const approve = await vault.approval(other);
        const hub = await other.hub(t);
        return Object.assign(approve, {
            async check(answer, rotationAnswer) {
                // Nothing that a rotation replaces depends on an approval, so this is refused only when it comes too late
                assert.equal(rotationAnswer.status, 200);
                const isApproved = answer.status === 200;
                const expected = isApproved ? { approved: true, userKey: userKey.toString("hex") } : { approved: false, userKey: null };
                assert.deepEqual(await approve.received(), expected);
                if (isApproved) await hub.through((m) => m[4]?.[0].Type === AUTH_RESPONSE);
                await pause(300);
                while (hub.hasPendingFrame) assert.notEqual((await hub.next())[4]?.[0].Type, AUTH_RESPONSE, "it was announced");
            },
        });
    },
    "shares the key with the contact": (vault, other) => () =>
        other.call("PUT", `/api/emergency-access/${vault.contactId}`, { type: 1, waitTimeDays: 7, keyEncrypted: vault.keyForContact() }),
    "shares the key with the organization": (vault, other) => () => vault.enroll(other),
    "changes the key pair of the passkey": async (vault, other) => vault.passkeyUpdate(other),
    "changes the password": (vault, other) => {
        const change = vault.passwordChange(other, `changed ${vault.password}`);
        return Object.assign(change.send, { done: change.done });
    },
    "rotates the key as well": async (vault, other) => {
        const rotation = await vault.passwordRotation(other);
        return Object.assign(() => rotation.send(), { done: rotation.done });
    },
};

// How another session deletes one of what a rotation encrypts again. `row` is where it was, and `isFree` tells that the
// account isn't revised, so that the deletion and the rotation don't exclude each other.
const deletion = (row, send, more) => Object.assign(send, { row, ...more });
const DELETIONS = {
    "deletes an item": async (vault, other) => {
        const { id } = await vault.addItem("item to delete");
        return deletion(`ciphers WHERE uuid = '${id}'`, () => other.call("DELETE", `/api/ciphers/${id}`));
    },
    "deletes an attachment": async (vault, other) => {
        await vault.addAttachment(await vault.itemNamed("plain item"));
        const { id, attachments } = await vault.itemNamed("plain item");
        const attachment = attachments.at(-1).id;
        return deletion(`attachments WHERE id = '${attachment}'`, () => other.call("DELETE", `/api/ciphers/${id}/attachment/${attachment}`));
    },
    "deletes a folder": async (vault, other) => {
        const { id } = await vault.addFolder("folder to delete");
        return deletion(`folders WHERE uuid = '${id}'`, () => other.call("DELETE", `/api/folders/${id}`));
    },
    "deletes a Send": async (vault, other) => {
        const { id } = await vault.addSend("Send to delete");
        return deletion(`sends WHERE uuid = '${id}'`, () => other.call("DELETE", `/api/sends/${id}`));
    },
    "removes the emergency contact": async (vault, other) => {
        if (!vault.contactId) await vault.addContact();
        const id = vault.contactId;
        return deletion(`emergency_access WHERE uuid = '${id}'`, () => other.call("DELETE", `/api/emergency-access/${id}`), {
            done: () => void (vault.contactId = undefined),
        });
    },
    "deletes the passkey": async (vault, other) => {
        if (!vault.passkeyId) await vault.addPasskey();
        const id = vault.passkeyId;
        const secret = { masterPasswordHash: vault.masterPasswordHash };
        return deletion(`webauthn_credentials WHERE uuid = '${id}'`, () => other.call("POST", `/api/webauthn/${id}/delete`, secret), {
            ...{ isFree: true, done: () => void (vault.passkeyId = undefined) },
        });
    },
};

// Whatever a rotation that was done at the same time has written
async function assertDeleted(server, { row }) {
    assert.deepEqual(await sql(server, `SELECT 'it is back' FROM ${row}`), []);
}

// What another session has locked or stored, but not committed, when the rotation comes. It is held at the statement `at`,
// for most the last one before the commit, which revises the account. `waits` tells whether the second has to wait for the
// first, and `expected` how the rotation and the write are answered. `late` is what both answer when the rotation is the
// one that is held, with all its locks but that of the account, or else at `lateAt`.
const REVISION = /^UPDATE "users" SET "updated_at"/;
const ACCOUNT_LOCK = /^SELECT .* FROM "users" .* FOR NO KEY UPDATE/s;
const PAUSED = {
    "an administrator who changes the membership": {
        ...{ at: /^DELETE FROM "groups_users"/, waits: true, expected: [409, 200], late: [200, 200] },
        prepare: (vault) => vault.memberChange(),
    },
    ...Object.fromEntries(Object.entries(DELETIONS).filter(([what]) => what !== "deletes the passkey").map(([what, prepare]) => [
        `a session that ${what}`,
        { at: REVISION, waits: true, expected: [409, 200], late: [200, 409], prepare: (vault) => prepare(vault, vault.device) },
    ])),
    // The rotation has read the passkey, and goes on to write
    "a session that deletes the passkey": {
        ...{ at: /^DELETE FROM "webauthn_credentials"/, lateAt: /^UPDATE "folders"/, waits: false, expected: [200, 200], late: [200, 200] },
        prepare: (vault) => DELETIONS["deletes the passkey"](vault, vault.device),
    },
    // Another account, which the rotation doesn't log out
    "the emergency contact, who leaves": {
        ...{ at: REVISION, waits: true, expected: [409, 200], late: [200, 200] },
        prepare: (vault) => DELETIONS["removes the emergency contact"](vault, vault.contact.device),
    },
    "a session that corrects the size of an attachment": {
        ...{ at: REVISION, waits: true, expected: [409, 200], late: [200, 409] },
        async prepare(vault) {
            const { id } = await vault.itemNamed("plain item");
            const data = { key: vault.sealed(newKey()), fileName: vault.sealed("added.txt"), fileSize: 400 };
            const { attachmentId } = await vault.device.ok("POST", `/api/ciphers/${id}/attachment/v2`, data);
            return () => vault.device.upload(`/api/ciphers/${id}/attachment/${attachmentId}`, "file", "file");
        },
    },
    // It locks nothing that the rotation has, and only meets it at the account
    "a session that adds an item": {
        ...{ at: REVISION, waits: false, expected: [200, 409], late: [409, 200] },
        prepare: (vault) => () => vault.device.call("POST", "/api/ciphers", vault.itemData("added")),
    },
    "a session that changes an item of its own and one of the organization": {
        ...{ at: REVISION, waits: true, expected: [409, 200], late: [200, 409] },
        prepare: (vault) => CONCURRENT["moves an item of its own and one of the organization to the trash"](vault, vault.device),
    },
    // It has the membership and goes on to lock the item
    "a session that shares an item": {
        ...{ at: /^SELECT .* FROM "ciphers" .* FOR UPDATE/s, waits: true, expected: [409, 200], late: [200, 400] },
        async prepare(vault) {
            const collectionIds = [await vault.collection()];
            const { id, revisionDate } = await vault.addItem("item to share");
            // The rotation saves the item as well, so it is refused for its date
            const cipher = vault.sharedItemData("item to share", { lastKnownRevisionDate: revisionDate });
            return () => vault.device.call("PUT", `/api/ciphers/${id}/share`, { cipher, collectionIds });
        },
    },
};

// Holds everybody who wants to write to the account until `action` is done
async function withAccountLocked(server, id, action) {
    // On PostgreSQL this is what a revision takes, which lets others add a row that refers to the account, but not commit it
    const strength = BACKEND === "postgresql" ? "NO KEY UPDATE" : "UPDATE";
    if (BACKEND !== "sqlite") return withRowLock(`SELECT uuid FROM users WHERE uuid = '${id}' FOR ${strength}`, action);
    const database = new DatabaseSync(join(server.dataFolder, "db.sqlite3"), { timeout: 5_000 });
    try {
        database.exec("BEGIN IMMEDIATE");
        const result = await action();
        database.exec("COMMIT");
        return result;
    } finally {
        database.close();
    }
}

// The entries in `count` parts, each with a name. Each part has a server and an account of its own.
const groups = (object, count) => Array.from({ length: count }, (_, i) => {
    const entries = Object.entries(object).filter((_, j) => j % count === i);
    return [entries.map(([name]) => name).join(", "), entries];
});

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

describe("a key rotation and another session", { ...ownServer, concurrency: 5 }, () => {
    test("it is refused when it does not match what is stored", async (t) => {
        const { recorder } = await start(t);
        const vault = await Vault.create(recorder, "stale");
        const other = await vault.session("other");
        for (const [change, [status, action, prepare = () => vault.passwordRotation()]] of Object.entries(PREPARED)) {
            await t.test(change, async () => {
                const { password } = vault;
                const rotation = await prepare(vault);
                await action(vault, other, rotation);
                const before = await vault.snapshot();
                assert.equal((await rotation.send()).status, status);
                assert.deepEqual(await vault.snapshot([password, rotation.password]), before);
            });
        }
    });

    // The set of the client may have more than what is stored: everything that is still there is encrypted again, and what
    // isn't stays away
    test("what was deleted since the client has read it stays deleted", async (t) => {
        const { server, recorder } = await start(t);
        const vault = await Vault.create(recorder, "deleted");
        for (const [what, prepare] of Object.entries(DELETIONS)) await t.test(`another session ${what}`, async () => {
            assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            const remove = await prepare(vault, await vault.session("other"));
            const rotation = await vault.passwordRotation();
            assert.equal((await remove()).status, 200);
            remove.done?.();
            const previous = await vault.snapshot();
            await succeed(rotation);
            await assertDeleted(server, remove);
            assert.deepEqual(await vault.snapshot(), rotated(previous, rotation));
        });
    });

    // Both have logged in with the old key and wait for the same account. Whichever is first wins, and the other is refused.
    // Only the server of the first can send mail, which an emergency contact had to answer.
    const RACES = [...groups(CONCURRENT, 4).map((group) => [...group, true]), ...groups(DELETIONS, 2).map((group) => [...group, false])];
    for (const [group, writes, sendsMail] of RACES) test(`both write at the same time: ${group}`, async (t) => {
        const mail = await MailSink.start();
        t.after(() => mail.stop());
        const { server, recorder, restart } = await start(t);
        const vault = await Vault.create(recorder, "concurrent");
        // To share the key with the organization
        const settings = sendsMail ? mail.env : {};
        if (sendsMail) await restart(settings);
        // The other session is on another server, unless SQLite keeps the database to one
        const replica = Proxy
            ? (await start(t, { ...settings, RSA_KEY_FILENAME: join(server.dataFolder, "rsa_key") })).recorder
            : recorder;

        // Sends one after the other while both have to wait. Returns whether the rotation was the first to be served.
        async function race(t, prepare, rotationFirst) {
            assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            const other = await vault.session("other", replica);
            const write = await prepare(vault, other, t);
            const previous = await vault.snapshot();
            const { password } = vault;
            const rotation = await vault.passwordRotation();
            const requests = rotationFirst ? [() => rotation.send(), write] : [write, () => rotation.send()];
            const answers = await withAccountLocked(server, vault.id, async () => {
                const sent = [];
                for (const request of requests) {
                    sent.push(request());
                    // Longer than it takes to hash the new password, which comes before the lock
                    await pause(600);
                }
                return sent;
            }).then((sent) => Promise.all(sent));
            const [rotationAnswer, answer] = rotationFirst ? answers : answers.reverse();
            const statuses = [rotationAnswer.status, answer.status];
            t.diagnostic([rotationAnswer, answer].map(({ status, body }) => `${status} ${body.message ?? ""}`).join(", "));
            for (const status of statuses) assert.ok([200, 409].includes(status), `answered with ${statuses}`);
            assert.ok(statuses.includes(200), `neither was done: ${statuses}`);

            if (rotationAnswer.status === 200) rotation.done();
            if (answer.status === 200) write.done?.();
            // This fails if anything is under another key than the account
            const found = await vault.snapshot([password, vault.password]);
            assert.equal(found.userKey, vault.userKey.toString("hex"));
            assert.equal(found.password, vault.password);
            if (answer.status !== 200) assert.deepEqual(found.content, previous.content, "a refused write left something");
            if (answer.status === 200 && write.row) await assertDeleted(server, write);
            await write.check?.(answer, rotationAnswer);
            if (write.isFree) {
                assert.deepEqual(statuses, [200, 200]);
                return rotationFirst;
            }
            // Only an approval can be done together with the rotation, as that replaces nothing that depends on it
            if (!write.check) assert.ok(statuses.includes(409), "both were done");
            return answer.status === 409;
        }

        for (const [what, prepare] of writes) {
            for (const rotationFirst of [true, false]) {
                await t.test(`${what}, ${rotationFirst ? "sent after the rotation" : "sent before the rotation"}`, async (t) => {
                    // Whoever waits for SQLite asks again after a while, so the first isn't always served first. Nor is who
                    // has added a row on PostgreSQL: it shares a lock on the account already, and then gets no place in
                    // the queue of those who want to change it.
                    const isOrdered = BACKEND === "mysql" || (BACKEND === "postgresql" && !/^adds an? (item|folder|Send)$/.test(what));
                    const attempts = isOrdered ? 1 : 8;
                    for (let i = 1; i <= attempts; i++) {
                        if (await race(t, prepare, rotationFirst) === rotationFirst) return;
                    }
                    assert.ok(!isOrdered, "they were served in another order");
                    t.diagnostic(`not served in this order in ${attempts} attempts`);
                });
            }
        }
    });

    test("the rotation locks in the order of everybody", needsPostgres, async (t) => {
        const mail = await MailSink.start();
        t.after(() => mail.stop());
        const { proxy, recorder, restart } = await start(t);
        const vault = await Vault.create(recorder, "lock-order");
        // To share the key with the organization
        await restart(mail.env);
        const tables = ["users_organizations", "ciphers", "attachments", "folders", "sends", "emergency_access", "users"];
        const isWrite = ({ sql }) => /^(INSERT|UPDATE|DELETE|WITH)/.test(sql);
        const lock = /^SELECT .* FOR (NO KEY UPDATE|UPDATE|SHARE|KEY SHARE)\b/s;
        for (const [type, { prepare }] of Object.entries(ROTATIONS)) await t.test(type, async () => {
            assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            const rotation = await prepare(vault);
            const trips = (await proxy.record(() => succeed(rotation))).filter(({ kind }) => kind === "execute");
            const locks = trips.filter(({ sql }) => lock.test(sql));
            assert.deepEqual(
                locks.map(({ sql, summary }) => `${summary}: ${lock.exec(sql)[1]}`),
                tables.map((table) => `SELECT ${table}: NO KEY UPDATE`),
            );
            assert.ok(trips.findIndex(isWrite) > trips.indexOf(locks.at(-1)), "something is written before the locks");
            // The new keys, with the revision. An upsert would have to wait for whoever has added something that refers to
            // the account.
            const saves = trips.filter(isWrite).map(({ summary }) => summary).filter((text) => /\busers\b/.test(text));
            assert.deepEqual(saves, ["UPDATE users"]);
            // What is deleted can't come back, and only the key pair of an upgrade is new
            const isInsert = ({ sql }) => /\bINSERT\b/.test(sql);
            const inserted = new Set(trips.filter(isInsert).map(({ summary }) => summary));
            assert.deepEqual([...inserted], type === "with a new password" ? [] : ["INSERT user_signature_key_pairs"]);

        });

        // Saving the recovery key takes the same locks as any other change of a membership
        await t.test("sharing the key with the organization", async () => {
            assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            const trips = await proxy.record(async () => assert.equal((await vault.enroll()).status, 200));
            const locks = trips.filter(({ kind, sql }) => kind === "execute" && lock.test(sql));
            assert.deepEqual(locks.map(({ summary }) => summary), ["SELECT organizations", "SELECT users_organizations"]);
        });
    });

    test("another session has stored something and not committed it", needsPostgres, async (t) => {
        const { server, proxy, recorder } = await start(t);
        const vault = await Vault.create(recorder, "paused");
        const replica = await start(t, { RSA_KEY_FILENAME: join(server.dataFolder, "rsa_key") });
        for (const [who, { at, lateAt = ACCOUNT_LOCK, waits, expected, late, prepare }] of Object.entries(PAUSED)) for (const isLate of [false, true]) {
            await t.test(`${who}${isLate ? ", and the rotation is held" : ""}`, async () => {
                const other = await vault.session("other", replica.recorder);
                const write = await prepare(vault);
                const rotation = await vault.passwordRotation(other);
                const { password } = vault;
                const requests = [() => rotation.send(), write];
                const [first, second] = isLate ? requests : requests.toReversed();
                const held = isLate ? replica.proxy : proxy;
                const fault = held.interrupt("hold", isLate ? lateAt : at);
                const firstAnswer = first();
                await until("the first is held", () => fault.fired);
                let isAnswered = false;
                const secondAnswer = second().finally(() => (isAnswered = true));
                // Longer than it takes, and shorter than anybody waits for a lock
                await Promise.race([secondAnswer, pause(2_500)]);
                held.clear();
                assert.equal(!isAnswered, waits, "whether the second waits");
                const answers = await Promise.all([firstAnswer, secondAnswer]);
                const [rotationAnswer, answer] = isLate ? answers : answers.toReversed();
                assert.deepEqual([rotationAnswer.status, answer.status], isLate ? late : expected);
                if (rotationAnswer.status === 200) rotation.done();
                if (answer.status === 200) write.done?.();
                if (answer.status === 200 && write.row) await assertDeleted(server, write);
                await vault.snapshot([password, vault.password]);
                assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
            });
        }
    });

    test("it is given up when it has to wait for too long", async (t) => {
        // InnoDB waits for 50 seconds otherwise
        const settings = BACKEND === "mysql" ? { DATABASE_CONN_INIT: "SET SESSION innodb_lock_wait_timeout = 2" } : {};
        const { server, recorder } = await start(t, settings);
        const vault = await Vault.create(recorder, "waiting");
        const session = await listeners(t, vault);
        const holders = { "the account": (action) => withAccountLocked(server, vault.id, action) };
        if (BACKEND === "postgresql") {
            const row = `SELECT uuid FROM users_organizations WHERE uuid = '${vault.membershipId}' FOR UPDATE`;
            holders["a membership"] = (action) => withRowLock(row, action);
        }
        const rotation = await vault.passwordRotation();
        const previous = await vault.snapshot();
        await session.since();
        for (const [what, hold] of Object.entries(holders)) {
            const { status, body, headers } = await hold(() => rotation.send());
            assert.deepEqual([status, body, headers["retry-after"]], [503, UNAVAILABLE, "5"], what);
            assert.deepEqual(await vault.snapshot(), previous, what);
            assert.equal((await vault.device.call("GET", "/api/accounts/profile")).status, 200, what);
            assert.deepEqual(await session.since(), SILENCE, what);
        }
        await succeed(rotation);
        assert.deepEqual(await vault.snapshot(), rotated(previous, rotation));
    });

    // Trying again won't help then, so it isn't the answer for an outage
    test("the database refuses what it writes for good", needsPostgres, async (t) => {
        const { server, recorder } = await start(t);
        const vault = await Vault.create(recorder, "refused");
        const rotation = await vault.passwordRotation();
        const previous = await vault.snapshot();
        const [{ id }] = (await vault.sync()).folders;
        const { create, drop } = refusal("postgresql", { table: "folders", operation: "UPDATE", value: id });
        await sql(server, create);
        const answer = await rotation.send().finally(() => sql(server, drop));
        assert.equal(answer.status, 500);
        assert.deepEqual(await vault.snapshot(), previous);
        await succeed(rotation);
    });

    // The rotation has read the membership, and only replaces its recovery key
    test("the membership ends meanwhile", async (t) => {
        const { server, recorder } = await start(t);
        const ends = { revoked: ["PUT", "/revoke"], removed: ["DELETE", ""] };
        for (const [state, [method, path]] of Object.entries(ends)) for (const rotationFirst of [true, false]) {
            await t.test(`${state}, ${rotationFirst ? "sent after the rotation" : "sent before the rotation"}`, async (t) => {
                const vault = await Vault.create(recorder, `${state}-${rotationFirst}`);
                const rotation = await vault.passwordRotation();
                const end = () => vault.owner.device.call(
                    method, `/api/organizations/${vault.organizationId}/users/${vault.membershipId}${path}`,
                );
                const requests = rotationFirst ? [() => rotation.send(), end] : [end, () => rotation.send()];
                const answers = await withAccountLocked(server, vault.id, async () => {
                    const sent = [];
                    for (const request of requests) {
                        sent.push(request());
                        await pause(600);
                    }
                    return sent;
                }).then((sent) => Promise.all(sent));
                const [rotationAnswer, answer] = rotationFirst ? answers : answers.reverse();
                t.diagnostic(`${rotationAnswer.status}, ${answer.status}`);
                assert.equal(answer.status, 200);
                assert.ok([200, 409].includes(rotationAnswer.status), `answered with ${rotationAnswer.status}`);
                if (rotationAnswer.status === 200) rotation.done();
                vault.isMember = state !== "removed";

                const status = () => sql(server, `SELECT status FROM users_organizations WHERE uuid = '${vault.membershipId}'`);
                const ended = await status();
                if (vault.isMember) assert.ok(Number(ended[0]) < 0, `the status is ${ended[0]}`);
                else assert.deepEqual(ended, []);
                await vault.snapshot();
                // So does one that comes later
                assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
                await succeed(await vault.passwordRotation());
                assert.deepEqual(await status(), ended);
                await vault.snapshot();
            });
        }
    });

    // Each change of an item of the organization revises both
    test("two members change the same items, which are favorites of both", async (t) => {
        const { server, recorder } = await start(t);
        const vault = await Vault.create(recorder, "favorites");
        const replica = Proxy ? (await start(t, { RSA_KEY_FILENAME: join(server.dataFolder, "rsa_key") })).recorder : recorder;
        const { owner } = vault;
        const ids = [];
        for (let i = 0; i < 2; i++) ids.push((await vault.addSharedItem("shared item", { favorite: true })).id);

        for (let round = 0; round < 6; round++) {
            const member = await vault.session("other", replica);
            const rotation = await vault.keyRotation();
            const edit = (device, id) => device.call("PUT", `/api/ciphers/${id}`, vault.sharedItemData("shared item", { favorite: round % 2 === 1 }));
            // The rotation comes after the others at first, and before them in the end
            const offset = (round - 2) * 15;
            const [rotationAnswer, ...answers] = await Promise.all([
                pause(Math.max(0, -offset)).then(() => rotation.send()),
                ...[...ids.map((id) => [owner.device, id]), ...ids.toReversed().map((id) => [member, id])]
                    .map(([device, id]) => pause(Math.max(0, offset)).then(() => edit(device, id))),
            ]);
            const statuses = [rotationAnswer, ...answers].map(({ status }) => status);
            t.diagnostic(statuses.join(", "));
            assert.deepEqual(statuses.slice(1, 3), [200, 200]);
            for (const status of statuses) assert.ok([200, 409].includes(status), `answered with ${statuses}`);
            if (rotationAnswer.status === 200) rotation.done();
            await vault.snapshot();
            assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
        }
    });
});

test("DB-08 organization purge and another member rotation serialize in both orders", needsPostgres, async (t) => {
    for (const rotationFirst of [false, true]) await t.test(rotationFirst ? "rotation first" : "purge first", async (t) => {
        const { server, proxy, recorder } = await start(t);
        const vault = await Vault.create(recorder, "purge-rotation");
        const collection = await vault.collection();
        const item = await vault.device.ok("POST", "/api/ciphers/create", {
            cipher: vault.sharedItemData("purged organization item"), collectionIds: [collection],
        });
        const replica = await start(t, { RSA_KEY_FILENAME: join(server.dataFolder, "rsa_key") });
        const rotating = await vault.session("rotating", replica.recorder);
        const rotation = await vault.keyRotation(rotating);
        const purge = () => vault.owner.device.call("POST", `/api/ciphers/purge?organizationId=${vault.organizationId}`,
            { masterPasswordHash: PASSWORD_HASH });
        const held = rotationFirst ? replica.proxy : proxy;
        const fault = held.interrupt("hold", rotationFirst ? /^SELECT .* FROM "users" .* FOR NO KEY UPDATE/s : /^DELETE FROM "ciphers"/);
        let first, second;
        try {
            first = rotationFirst ? rotation.send() : purge();
            await Promise.race([fault.held, first.then(({ status }) => { throw new Error(`missed purge/rotation barrier: ${status}`); })]);
            second = rotationFirst ? purge() : rotation.send();
            await pause(150);
        } finally { held.clear(); }
        const answers = await Promise.all([first, second]);
        assert.deepEqual(answers.map(({ status }) => status), rotationFirst ? [409, 200] : [200, 200]);
        if (rotationFirst) {
            // Purge revised this member after the rotation request authenticated: its old snapshot must be refused.
            await vault.snapshot();
            assert.equal((await rotating.login(vault.masterPasswordHash)).status, 200);
            const fresh = await vault.keyRotation(rotating);
            assert.equal((await fresh.send()).status, 200);
            fresh.done();
        } else rotation.done();
        await vault.snapshot();
        assert.deepEqual(await sql(server, `SELECT count(*) FROM ciphers WHERE uuid='${item.id}'`), ["0"]);
    });
});
