// The rotation of the account key, as docs/ha/DB-05-atomic-key-rotation.md describes it: all or nothing, wherever it is
// interrupted and whoever else writes at the same time. The client of vault-client.mjs decrypts everything for real to
// find out which key it is under.

import assert from "node:assert/strict";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { before, describe, test } from "node:test";

import { startRelay } from "./bus-01-relay.mjs";
import { pushSkip } from "./bus-01-scenario.mjs";
import { admin, sql, withRowLock } from "./database.mjs";
import { EXTERNAL_URL, Recorder, Server, until } from "./lib.mjs";
import { MailSink } from "./mail.mjs";
import { MysqlProxy } from "./mysql-proxy.mjs";
import { PostgresProxy } from "./pg-proxy.mjs";
import { Vault, newKey } from "./vault-client.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
const BACKEND = DATABASE_URL ? new URL(DATABASE_URL).protocol.slice(0, -1) : "sqlite";
const Proxy = { postgresql: PostgresProxy, mysql: MysqlProxy }[BACKEND];
const ownServer = { skip: EXTERNAL_URL && "needs a server of its own" };

const ORIGIN = "http://localhost";
const FOLDER_UPDATED = 8;
const LOG_OUT = 11;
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
                // Each of these is a row: the revision, 2 folders, a contact, an organization, a passkey, 2 Sends, 3 items,
                // 2 attachments, a trusted device and the account. Around those are BEGIN, what it reads, and COMMIT.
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
    "restores an item": async (vault, other) => {
        const { id } = await vault.itemNamed("item in the trash");
        return () => other.call("PUT", `/api/ciphers/${id}/restore`);
    },
    "moves an item to another folder": async (vault, other) => {
        const { id } = await vault.itemNamed("plain item");
        return () => other.call("PUT", `/api/ciphers/${id}/partial`, { folderId: null, favorite: false });
    },
    "deletes an item": async (vault, other) => {
        const { id } = await vault.addItem("item to delete");
        return () => other.call("DELETE", `/api/ciphers/${id}`);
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
    "trusts its device": (vault, other) => () =>
        other.call("PUT", `/api/devices/${vault.device.id}/keys`, vault.trust(vault.userKey), { token: vault.device.token }),
    "shares the key with the contact": (vault, other) => () =>
        other.call("PUT", `/api/emergency-access/${vault.contactId}`, { type: 1, waitTimeDays: 7, keyEncrypted: vault.keyForContact() }),
    "shares the key with the organization": (vault, other) => () => vault.enroll(other),
    "changes the keys of the passkey": async (vault, other) => vault.passkeyUpdate(other),
    "changes the password": (vault, other) => {
        const change = vault.passwordChange(other, `changed ${vault.password}`);
        return Object.assign(change.send, { done: change.done });
    },
    "rotates the key as well": async (vault, other) => {
        const rotation = await vault.passwordRotation(other);
        return Object.assign(() => rotation.send(), { done: rotation.done });
    },
};

// Holds everybody who wants to write to the account until `action` is done
async function withAccountLocked(server, id, action) {
    if (BACKEND !== "sqlite") return withRowLock(`SELECT uuid FROM users WHERE uuid = '${id}' FOR UPDATE`, action);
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

    // Both have logged in with the old key and wait for the same account. Whichever is first wins, and the other is refused.
    for (const [group, writes] of groups(CONCURRENT, 4)) test(`both write at the same time: ${group}`, async (t) => {
        const mail = await MailSink.start();
        t.after(() => mail.stop());
        const { server, recorder, restart } = await start(t);
        const vault = await Vault.create(recorder, "concurrent");
        // To share the key with the organization
        await restart(mail.env);
        // The other session is on another server, unless SQLite keeps the database to one
        const replica = Proxy
            ? (await start(t, { ...mail.env, RSA_KEY_FILENAME: join(server.dataFolder, "rsa_key") })).recorder
            : recorder;
        for (const [what, prepare] of writes) {
            for (const isFirst of [true, false]) {
                await t.test(`${what}, ${isFirst ? "sent after the rotation" : "sent before the rotation"}`, async (t) => {
                    assert.equal((await vault.device.login(vault.masterPasswordHash)).status, 200);
                    const other = await vault.session("other", replica);
                    const write = await prepare(vault, other);
                    const previous = await vault.snapshot();
                    const { password } = vault;
                    const rotation = await vault.passwordRotation();
                    const requests = isFirst ? [() => rotation.send(), write] : [write, () => rotation.send()];
                    const answers = await withAccountLocked(server, vault.id, async () => {
                        const sent = [];
                        for (const request of requests) {
                            sent.push(request());
                            // Longer than it takes to hash the new password, which comes before the lock
                            await pause(600);
                        }
                        return sent;
                    }).then((sent) => Promise.all(sent));
                    const [rotationAnswer, answer] = isFirst ? answers : answers.reverse();
                    const statuses = [rotationAnswer.status, answer.status];
                    t.diagnostic([rotationAnswer, answer].map(({ status, body }) => `${status} ${body.message ?? ""}`).join(", "));
                    for (const status of statuses) assert.ok([200, 409].includes(status), `answered with ${statuses}`);
                    assert.ok(statuses.includes(200), `neither was done: ${statuses}`);

                    if (rotationAnswer.status === 200) rotation.done();
                    else if (answer.status === 200) write.done?.();
                    // This fails if anything is under another key than the account
                    const found = await vault.snapshot([password, vault.password]);
                    assert.equal(found.userKey, vault.userKey.toString("hex"));
                    assert.equal(found.password, vault.password);
                    if (answer.status !== 200) assert.deepEqual(found.content, previous.content, "a refused write left something");
                    // Only what has no content of its own can be done together with the rotation
                    if (rotationAnswer.status === 200 && answer.status === 200) assert.deepEqual(found.content, previous.content);
                });
            }
        }
    });
});
