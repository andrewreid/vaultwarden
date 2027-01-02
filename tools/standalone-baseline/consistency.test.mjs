// What is left behind when an operation is interrupted between two of its writes, as docs/ha/DB-01-consistency-boundaries.md
// lists them. A proxy between the server and PostgreSQL interrupts at a chosen statement, see pg-proxy.mjs.
//
// Each test states what the server leaves today and what it has to leave once the package named in `NOW` is done.
// A package that gets there changes its line in `NOW` from CURRENT to TARGET.

import assert from "node:assert/strict";
import { before, describe, test } from "node:test";
import { isDeepStrictEqual } from "node:util";

import { PASSWORD_HASH, encrypted, signUp } from "./lib.mjs";
import { sql } from "./database.mjs";
import { applyClientResponse, expectUnavailable } from "./iam04-client.mjs";
import {
    collectionsOf, createOrganization, fileContent, fileSendData, importData, invite, join, login, migrate, needsPostgres,
    organizationData, sendData, startThroughProxy, sync,
} from "./through-proxy.mjs";

const CURRENT = "current";
const TARGET = "target";

const NOW = {
    "rotation, interrupted": CURRENT, // DB-05
    "rotation, item added meanwhile": CURRENT, // DB-05
    "password change, interrupted": CURRENT, // DB-05, which has to take it on: no package names it
    "item edit, interrupted": TARGET, // DB-06
    "item delete, interrupted": TARGET, // DB-06
    "organization creation, interrupted": TARGET, // DB-06
    "collection access, interrupted": TARGET, // DB-06
    "member removal, failed": TARGET, // BUS-04
    "member revocation, revision lost": TARGET, // DB-04
    "import, revision lost": TARGET, // DB-04
    "import, answer to the commit lost": TARGET, // DB-04
    "sync between a revision and its data": TARGET, // DB-04
    "file Send delete, interrupted": TARGET, // DB-06 rows before bytes
    "sync, query failed": TARGET, // IAM-04
    "session, query failed": TARGET, // IAM-04
    "session, write failed": TARGET, // IAM-04
    "policy, query failed": TARGET, // IAM-04
    "emergency contacts, query failed": TARGET, // IAM-04
};

// `states` has what is left today and at the target. The target can be a list, when there is more than one way to get there.
function leaves(name, state, states) {
    const targets = [states[TARGET]].flat();
    for (const target of targets) assert.notDeepEqual(states[CURRENT], target);
    const expected = NOW[name] === CURRENT ? [states[CURRENT]] : targets;
    if (expected.some((one) => isDeepStrictEqual(state, one))) return;
    assert.deepEqual(state, expected[0], `${name}: not what it leaves at the ${NOW[name]}`);
}

// The statements to interrupt
const into = (table) => new RegExp(`^(?:WITH changed AS \\()?INSERT INTO "${table}"`);
const from = (table) => new RegExp(`^SELECT .* FROM \\(*"${table}"`, "s");
const deleteFrom = (table) => new RegExp(`^DELETE\\s+FROM "${table}"`);
const REVISION = /\bUPDATE (?:"users"|users) SET "?updated_at"?/;
const COMMIT = /^COMMIT/;
// A replacement pool connection can initialize concurrently with a recorded request. Those session settings are not
// mutation boundaries and need not recur when that request is repeated on an existing connection.
const CONNECTION_INIT = /^(?:SET TIME ZONE 'UTC'|SET CLIENT_ENCODING TO 'UTF8')$/;

const LOG_OUT = 11;
const SYNC_ORG_KEYS = 6;
const FOLDER_CREATED = 7;
const CIPHER_UPDATED = 0;

async function start(t, env) {
    const service = await startThroughProxy(env);
    t.after(service.stop);
    return {
        ...service,
        // Runs `action` with a fault, and returns its answer. The fault has to happen, and if it comes after the statement,
        // PostgreSQL must have done what `completed` says.
        async interrupted([mode, sql, { completed, ...options } = {}], action) {
            const fault = service.proxy.interrupt(mode, sql, options);
            try {
                return await action();
            } finally {
                service.proxy.clear();
                assert.ok(fault.fired, `no statement matched ${sql}`);
                assert.equal(fault.completed, completed);
            }
        },
        // Calls `request`, and runs `action` while it waits at the statement. Returns what both return. Nothing here waits
        // without an end: a request times out, and if it is answered without having been held, that is an error.
        async whileHeld(sql, request, action) {
            const fault = service.proxy.interrupt("hold", sql);
            try {
                const held = request();
                const early = held.then(() => Promise.reject(new Error(`nothing was held at ${sql}`)));
                await Promise.race([fault.held, early]);
                const meanwhile = await action();
                service.proxy.clear();
                return [await held, meanwhile];
            } finally {
                service.proxy.clear();
            }
        },
    };
}

// What a client makes of an answer: that the server is in trouble, or whatever `details` finds in it
const outcome = ({ status, body }, details = () => ({})) => (status >= 500 ? "outage" : { status, ...details(body) });

const revisionOf = (device) => device.ok("GET", "/api/accounts/revision-date");
const createFolder = (device, name) => device.ok("POST", "/api/folders", { name: encrypted(name) });
const createItem = (device, name, extra) => device.ok("POST", "/api/ciphers", login(name, extra));

async function secondDevice(device) {
    const second = device.recorder.device(device.account, "second");
    await second.login();
    return second;
}

// The types of the notifications that `hub` got so far, other than those of the folder that proves that there are no more
async function notified(hub, device) {
    const { id } = await createFolder(device, "marker");
    const events = await hub.through((m) => m[4]?.[0].Type === FOLDER_CREATED && m[4][0].Payload.Id === id);
    return events.slice(0, -1).map((m) => m[4]?.[0].Type);
}

// Each has a server of its own, so they can run at the same time.
describe("interrupted between writes", { ...needsPostgres, concurrency: 4 }, () => {
    before(migrate);

    const NEW_PASSWORD = Buffer.from("another synthetic hash").toString("base64");
    const OLD = "old";
    const NEW = "new";
    const ROTATED = ["folder", "first item", "second item"];
    const ageOf = (value, label) => [OLD, NEW].find((age) => value === encrypted(`${label}, ${age} key`));

    // An account with one of each, encrypted with the old key, and the request that replaces that key. Its device is a
    // trusted one, so it has a copy of the account key that doesn't need the password.
    async function accountToRotate(recorder, name) {
        const device = await signUp(recorder, name);
        const trusted = (age) => ({
            encryptedUserKey: encrypted(`trusted device, ${age} key`),
            encryptedPublicKey: encrypted(`public key, ${age} key`),
        });
        const deviceKeys = { ...trusted(OLD), encryptedPrivateKey: encrypted("device private key") };
        await device.ok("PUT", `/api/devices/${device.id}/keys`, deviceKeys);
        const folder = await createFolder(device, `folder, ${OLD} key`);
        const items = [];
        for (const label of ["first item", "second item"]) items.push(await createItem(device, `${label}, ${OLD} key`));
        const oldSend = sendData(recorder, { key: encrypted(`Send, ${OLD} key`) });
        const send = await device.ok("POST", "/api/sends", oldSend);
        const { email } = device.account;
        const { profile } = await sync(device);
        const rotate = () =>
            device.call("POST", "/api/accounts/key-management/rotate-user-account-keys", {
                oldMasterKeyAuthenticationHash: PASSWORD_HASH,
                accountUnlockData: {
                    masterPasswordUnlockData: {
                        ...{ kdfType: 0, kdfIterations: 600_000, email, masterPasswordSalt: email },
                        ...{ masterKeyAuthenticationHash: NEW_PASSWORD, masterPasswordHint: null },
                        masterKeyEncryptedUserKey: encrypted(`account, ${NEW} key`),
                    },
                    ...{ emergencyAccessUnlockData: [], organizationAccountRecoveryUnlockData: [] },
                    ...{ passkeyUnlockData: [], v2UpgradeToken: null },
                    deviceKeyUnlockData: [{ deviceId: device.id, ...trusted(NEW) }],
                },
                accountKeys: {
                    userKeyEncryptedAccountPrivateKey: encrypted(`private key, ${NEW} key`),
                    accountPublicKey: profile.accountKeys?.publicKeyEncryptionKeyPair.publicKey ?? profile.publicKey,
                },
                accountData: {
                    folders: [{ id: folder.id, name: encrypted(`folder, ${NEW} key`) }],
                    sends: [{ ...oldSend, id: send.id, key: encrypted(`Send, ${NEW} key`) }],
                    ciphers: items.map(({ id }, i) => login(`${ROTATED[i + 1]}, ${NEW} key`, { id })),
                },
            });
        return { device, rotate };
    }

    // Which key everything is encrypted with, as a client finds it that logs in afterwards. `account` is the key that the
    // password gives, `device` the one that the trusted device has.
    async function keysOf(device, proxy) {
        const client = device.recorder.device(device.account, "afterwards");
        const { status } = await client.login();
        const account = status === 200 ? OLD : NEW;
        if (account === NEW) assert.equal((await client.login(NEW_PASSWORD)).status, 200);
        const { profile, folders, sends, ciphers } = await sync(client);
        assert.equal(profile.key, encrypted(account === OLD ? "user key" : `account, ${NEW} key`));
        const items = ["first item", "second item"].map((label) =>
            ciphers.map(({ name }) => ageOf(name, label)).find(Boolean),
        );
        const [[wrapped]] = await proxy.query(`SELECT encrypted_user_key FROM devices WHERE uuid = '${device.id}'`);
        return {
            ...{ account, device: ageOf(wrapped, "trusted device") },
            ...{ folder: ageOf(folders[0].name, "folder"), send: ageOf(sends[0].key, "Send"), items },
        };
    }

    test("key rotation", async (t) => {
        const { recorder, proxy, interrupted } = await start(t);
        // `access` is whether the access token from before is still good, `refresh` the same for the refresh token
        const nothing = {
            ...{ account: OLD, device: OLD, folder: OLD, send: OLD, items: [OLD, OLD] },
            ...{ access: 200, refresh: 200 },
        };
        // In the order of the writes
        const stages = [
            ["before the trusted device", ["cut", into("devices")], { ...nothing, folder: NEW }],
            ["before the Send", ["cut", into("sends")], { ...nothing, folder: NEW, device: NEW }],
            ["before the first item", ["cut", into("ciphers")], { ...nothing, folder: NEW, device: NEW, send: NEW }],
            [
                "before the second item",
                ["cut", into("ciphers"), { skip: 1 }],
                { ...nothing, folder: NEW, device: NEW, send: NEW, items: [NEW, OLD] },
            ],
            [
                "before the sessions end",
                ["cut", into("devices"), { skip: 1 }],
                { ...nothing, folder: NEW, device: NEW, send: NEW, items: [NEW, NEW] },
            ],
            [
                // The password gives a key that can't read what is left. Only the trusted device has the key that can.
                "before the account",
                ["cut", into("users")],
                { ...nothing, folder: NEW, device: NEW, send: NEW, items: [NEW, NEW], refresh: 400 },
            ],
        ];
        for (const [i, [stage, fault, current]] of stages.entries()) {
            await t.test(stage, async () => {
                const { device, rotate } = await accountToRotate(recorder, `rotation-${i}`);
                assert.equal((await interrupted(fault, rotate)).status, i === 2 || i === 3 ? 503 : 400);
                const state = {
                    ...(await keysOf(device, proxy)),
                    access: (await device.call("GET", "/api/accounts/revision-date")).status,
                    refresh: (await device.refresh()).status,
                };
                leaves("rotation, interrupted", state, { current, target: nothing });
            });
        }
        await t.test("not interrupted", async () => {
            const { device, rotate } = await accountToRotate(recorder, "rotation");
            assert.equal((await rotate()).status, 200);
            assert.deepEqual(await keysOf(device, proxy), {
                ...{ account: NEW, device: NEW, folder: NEW, send: NEW, items: [NEW, NEW] },
            });
            assert.equal((await device.call("GET", "/api/accounts/revision-date")).status, 401);
            assert.equal((await device.refresh()).status, 400);
        });
    });

    test("key rotation while another device adds an item", async (t) => {
        const { recorder, proxy, whileHeld } = await start(t);
        const { device, rotate } = await accountToRotate(recorder, "alice");
        const other = await secondDevice(device);
        const name = "rotation, item added meanwhile";
        const item = login(`added, ${OLD} key`);
        // Today the item is added while the rotation is held. At the target it may have to wait for the rotation, and only
        // then is there a limit to how long the rotation waits for it.
        let adding;
        const [rotation] = await whileHeld(into("users"), rotate, async () => {
            adding = other.call("POST", "/api/ciphers", item);
            if (NOW[name] === CURRENT) return adding;
            let timer;
            await Promise.race([adding, new Promise((resolve) => (timer = setTimeout(resolve, 3000)))]);
            clearTimeout(timer);
        });
        const added = await adding;

        const { account } = await keysOf(device, proxy);
        const client = recorder.device(device.account, "reader");
        await client.login(account === OLD ? PASSWORD_HASH : NEW_PASSWORD);
        const stored = (await sync(client)).ciphers.find(({ name }) => name === item.name);
        // What is stored is what was answered
        assert.equal(account, rotation.status === 200 ? NEW : OLD);
        assert.equal(stored?.id, added.status === 200 ? added.body.id : undefined);
        if (stored) assert.equal(stored.login.password, item.login.password);
        const answer = ({ status }) => (status >= 400 && status < 500 ? "refused" : status);
        leaves(name, { rotation: answer(rotation), added: answer(added) }, {
            // It is encrypted with a key that is gone
            current: { rotation: 200, added: 200 },
            target: [
                { rotation: 200, added: "refused" },
                { rotation: "refused", added: 200 },
            ],
        });
    });

    test("password change", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const second = await secondDevice(alice);
        const hub = await second.hub(t);
        const { status } = await interrupted(["cut", into("users")], () =>
            alice.call("POST", "/api/accounts/password", {
                ...{ masterPasswordHash: PASSWORD_HASH, masterPasswordHint: null },
                ...{ newMasterPasswordHash: NEW_PASSWORD, key: encrypted(`account, ${NEW} key`) },
            }),
        );
        assert.equal(status, 400);
        assert.equal((await recorder.device(alice.account, "afterwards").login()).status, 200, "the password is the old one");
        // This needs the access token of the second device, which is still good
        const loggedOut = (await notified(hub, second)).includes(LOG_OUT);
        leaves(
            "password change, interrupted",
            { loggedOut, refresh: (await second.refresh()).status },
            // BUS-04 took the logout away that came although the password was not saved
            { current: { loggedOut: false, refresh: 400 }, target: { loggedOut: false, refresh: 200 } },
        );
    });

    test("edit of an item with its folder, favorite and attachment", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const folders = { [OLD]: await createFolder(alice, OLD), [NEW]: await createFolder(alice, NEW) };
        const nothing = { revisionMoved: false, attachment: [OLD, OLD], name: OLD, folder: OLD, favorite: false };
        const attachment = [NEW, NEW];
        const stages = [
            // The attachment already has the name and the key that belong to the edit
            ["before the item", ["cut", into("ciphers")], { ...nothing, revisionMoved: true, attachment }],
            [
                "between the folders",
                ["cut", into("folders_ciphers")],
                { revisionMoved: true, attachment, name: NEW, folder: null, favorite: false },
            ],
            [
                "before the favorite",
                ["cut", into("favorites")],
                { revisionMoved: true, attachment, name: NEW, folder: NEW, favorite: false },
            ],
        ];
        for (const [stage, fault, current] of stages) {
            await t.test(stage, async () => {
                const { id } = await createItem(alice, OLD, { folderId: folders[OLD].id });
                const { attachmentId } = await alice.ok("POST", `/api/ciphers/${id}/attachment/v2`, {
                    ...{ key: encrypted(`${OLD} key`), fileName: encrypted(OLD), fileSize: fileContent.length },
                });
                const revision = await revisionOf(alice);
                const { status } = await interrupted(fault, () =>
                    alice.call("PUT", `/api/ciphers/${id}`, {
                        ...login(NEW, { folderId: folders[NEW].id, favorite: true }),
                        attachments2: { [attachmentId]: { fileName: encrypted(NEW), key: encrypted(`${NEW} key`) } },
                    }),
                );
                assert.equal(status, 503);
                const item = await alice.ok("GET", `/api/ciphers/${id}`);
                const age = (value, suffix = "") => [OLD, NEW].find((name) => value === encrypted(name + suffix));
                const state = {
                    revisionMoved: (await revisionOf(alice)) !== revision,
                    attachment: [age(item.attachments[0].fileName), age(item.attachments[0].key, " key")],
                    name: age(item.name),
                    folder: [OLD, NEW].find((name) => folders[name].id === item.folderId) ?? null,
                    favorite: item.favorite,
                };
                leaves("item edit, interrupted", state, { current, target: nothing });
            });
        }
    });

    test("delete of an item", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const folder = await createFolder(alice, "folder");
        const { id } = await createItem(alice, "item", { folderId: folder.id, favorite: true });
        const reserved = await alice.ok("POST", `/api/ciphers/${id}/attachment/v2`, {
            ...{ key: encrypted("key"), fileName: encrypted("file"), fileSize: fileContent.length },
        });
        assert.equal((await alice.upload(`/api${reserved.url}`, "file", fileContent)).status, 200);
        const granted = await alice.ok("GET", `/api/ciphers/${id}/attachment/${reserved.attachmentId}`);
        const download = async () => (await recorder.call("anyone", "GET", granted.url)).body;
        assert.equal(await download(), fileContent);
        const { status } = await interrupted(["cut", deleteFrom("ciphers")], () => alice.call("DELETE", `/api/ciphers/${id}`));
        assert.equal(status, 503);
        const item = await alice.ok("GET", `/api/ciphers/${id}`);
        const state = {
            inFolder: item.folderId !== null,
            favorite: item.favorite,
            attachments: item.attachments?.length ?? 0,
            file: (await download()) === fileContent,
        };
        leaves("item delete, interrupted", state, {
            current: { inFolder: false, favorite: false, attachments: 0, file: false },
            target: { inFolder: true, favorite: true, attachments: 1, file: true },
        });
    });

    test("creation of an organization", async (t) => {
        const { recorder, proxy, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const { status } = await interrupted(["cut", into("collections")], () =>
            alice.call("POST", "/api/organizations", organizationData(alice)),
        );
        assert.equal(status, 503);
        // From the tables, as rows that the account can't see are left behind just the same
        const org = `SELECT uuid FROM organizations WHERE billing_email = '${alice.account.email}'`;
        const [counts] = await proxy.query(`SELECT (SELECT count(*) FROM (${org}) AS orgs),
            (SELECT count(*) FROM users_organizations WHERE org_uuid IN (${org})),
            (SELECT count(*) FROM collections WHERE org_uuid IN (${org}))`);
        const [organizations, memberships, collections] = counts.map(Number);
        const { profile } = await sync(alice);
        leaves(
            "organization creation, interrupted",
            { organizations, memberships, collections, seen: profile.organizations.length },
            {
                current: { organizations: 1, memberships: 1, collections: 0, seen: 1 },
                target: { organizations: 0, memberships: 0, collections: 0, seen: 0 },
            },
        );
    });

    test("membership and access", async (t) => {
        const { recorder, proxy, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const members = [await signUp(recorder, "bob"), await signUp(recorder, "carol")];
        const [bob] = members;
        const org = await createOrganization(alice);
        const ids = await join(alice, org.id, await collectionsOf(alice, org.id), members);
        const organizationsOf = async (device) => (await sync(device)).profile.organizations.length;

        await t.test("new collection for two members", async () => {
            const name = encrypted("for two");
            const { status } = await interrupted(["cut", into("users_collections"), { skip: 1 }], () =>
                alice.call("POST", `/api/organizations/${org.id}/collections`, {
                    ...{ name, externalId: null, groups: [] },
                    users: ids.map((id) => ({ id, readOnly: false, hidePasswords: false, manage: false })),
                }),
            );
            assert.equal(status, 503);
            // From the tables, as a row that nobody can see is left behind just the same
            const rows = await proxy.query(`SELECT c.uuid, a.user_uuid FROM collections c
                LEFT JOIN users_collections a ON a.collection_uuid = c.uuid
                WHERE c.org_uuid = '${org.id}' AND c.name = '${name}'`);
            const collections = new Set(rows.map(([id]) => id)).size;
            const grantees = rows.map(([, userId]) => userId).filter(Boolean);
            const views = [await sync(members[0]), await sync(members[1])];
            const seenBy = views.map((view) => view.collections.some((c) => c.name === name));
            leaves("collection access, interrupted", { collections, grantees, seenBy }, {
                current: { collections: 1, grantees: [views[0].profile.id], seenBy: [true, false] },
                target: { collections: 0, grantees: [], seenBy: [false, false] },
            });
        });

        await t.test("a collection grant rolls back with its own revision", async () => {
            const name = encrypted("failed revision grant");
            const granted = encrypted("successful revision grant");
            const initial = await revisionOf(bob);
            await alice.ok("POST", `/api/organizations/${org.id}/collections`, {
                name: granted, externalId: null, groups: [],
                users: [{ id: ids[0], readOnly: false, hidePasswords: false, manage: false }],
            });
            const before = await revisionOf(bob);
            assert.ok(before > initial, "committing the grant advances the recipient's revision");
            assert.ok((await sync(bob)).collections.some((collection) => collection.name === granted));
            const answer = await interrupted(["fail", REVISION], () =>
                alice.call("POST", `/api/organizations/${org.id}/collections`, {
                    name, externalId: null, groups: [],
                    users: [{ id: ids[0], readOnly: false, hidePasswords: false, manage: false }],
                }));
            assert.equal(answer.status, 503);
            assert.equal(await revisionOf(bob), before);
            assert.ok(!(await sync(bob)).collections.some((collection) => collection.name === name));
        });

        await t.test("removal that fails", async () => {
            const hub = await bob.hub(t);
            const { status } = await interrupted(["fail", deleteFrom("users_organizations")], () =>
                alice.call("DELETE", `/api/organizations/${org.id}/users/${ids[0]}`),
            );
            assert.equal(status, 503);
            assert.equal(await organizationsOf(bob), 1, "the member is still there");
            const announced = (await notified(hub, bob)).includes(SYNC_ORG_KEYS);
            leaves("member removal, failed", { announced }, { current: { announced: true }, target: { announced: false } });
        });

        await t.test("revocation that loses its revision", async () => {
            const revision = await revisionOf(bob);
            await interrupted(["fail", REVISION, { always: true }], () =>
                alice.call("PUT", `/api/organizations/${org.id}/users/${ids[0]}/revoke`),
            );
            const revisionMoved = (await revisionOf(bob)) !== revision;
            leaves(
                "member revocation, revision lost",
                { revoked: (await organizationsOf(bob)) === 0, revisionMoved },
                { current: { revoked: true, revisionMoved: false }, target: { revoked: false, revisionMoved: false } },
            );
        });
    });

    test("import", async (t) => {
        const { recorder, interrupted } = await start(t);
        const importThree = async (fault) => {
            const alice = await signUp(recorder, `import-${fault[0]}`);
            const revision = await revisionOf(alice);
            const { status } = await interrupted(fault, () => alice.call("POST", "/api/ciphers/import", importData(3)));
            const { ciphers } = await sync(alice);
            const revisionMoved = (await revisionOf(alice)) !== revision;
            return { ok: status === 200, items: ciphers.length, revisionMoved };
        };
        await t.test("cut halfway", async () => {
            // One transaction, so this is at its target already
            const state = await importThree(["cut", into("ciphers"), { skip: 1 }]);
            assert.deepEqual(state, { ok: false, items: 0, revisionMoved: false });
        });
        await t.test("that loses its revision", async () => {
            leaves("import, revision lost", await importThree(["fail", REVISION, { always: true }]), {
                current: { ok: true, items: 3, revisionMoved: false },
                target: { ok: false, items: 0, revisionMoved: false },
            });
        });
        await t.test("that doesn't learn that it was committed", async () => {
            leaves("import, answer to the commit lost", await importThree(["cut-after", COMMIT, { completed: "COMMIT" }]), {
                current: { ok: false, items: 3, revisionMoved: false },
                target: { ok: false, items: 3, revisionMoved: true },
            });
        });
    });

    test("sync between a revision and its data", async (t) => {
        const { recorder, whileHeld } = await start(t);
        const alice = await signUp(recorder, "alice");
        const second = await secondDevice(alice);
        let lastSync;
        const [folder, before] = await whileHeld(into("folders"), () => createFolder(alice, "folder"), async () => {
            lastSync = Date.now();
            const snapshot = await sync(second);
            // Give the wall clock time to leave the millisecond when the other device began its sync.
            while (Date.now() === lastSync) await new Promise(setImmediate);
            return snapshot;
        });
        assert.equal(before.folders.length, 0);
        assert.equal((await sync(second)).folders[0].id, folder.id);
        // A client only syncs again when the revision is later than the start of its last sync, by its own clock. So at
        // the target the revision isn't only stored with the data, but also taken late enough.
        // https://github.com/bitwarden/clients/blob/e1ebafd5dabb73fd26bf9c61dc512d414ed8ca80/libs/common/src/platform/sync/default-sync.service.ts#L260-L280
        const syncsAgain = (await revisionOf(second)) > lastSync;
        leaves("sync between a revision and its data", { syncsAgain }, {
            current: { syncsAgain: false },
            target: { syncsAgain: true },
        });
    });

    test("a sync begun while COMMIT is held can outrun the committed revision", async (t) => {
        const { recorder, whileHeld } = await start(t);
        const alice = await signUp(recorder, "commit-clock");
        const second = await secondDevice(alice);
        const revision = await revisionOf(second);
        const hub = await second.hub(t);
        let lastSync;
        const [folder, before] = await whileHeld(COMMIT, () => createFolder(alice, "held folder"), async () => {
            const holding = Date.now();
            do {
                await new Promise(setImmediate);
                lastSync = Date.now();
            } while (lastSync <= holding);
            assert.equal(await revisionOf(second), revision);
            const before = await sync(second);
            const messages = await hub.throughKeepAlive();
            assert.ok(messages.every((message) => message[4]?.[0]?.Type !== FOLDER_CREATED));
            return before;
        });
        assert.ok(!before.folders.some(({ id }) => id === folder.id));
        const after = await revisionOf(second);
        assert.ok(after > revision);
        assert.ok(after < lastSync);
        assert.ok((await sync(second)).folders.some(({ id }) => id === folder.id));
        await hub.through((message) => message[4]?.[0]?.Type === FOLDER_CREATED && message[4][0].Payload.Id === folder.id);
    });

    test("cipher PUT only sends its update after COMMIT", async (t) => {
        const { recorder, whileHeld } = await start(t);
        const alice = await signUp(recorder, "cipher-commit");
        const { id } = await createItem(alice, "before commit");
        const second = await secondDevice(alice);
        const hub = await second.hub(t);
        const isEdit = (message) => message[4]?.[0]?.Type === CIPHER_UPDATED && message[4][0].Payload.Id === id;
        const revision = await revisionOf(second);
        const put = () => alice.ok("PUT", `/api/ciphers/${id}`, login("after commit"));
        const [, earlyNotification] = await whileHeld(COMMIT, put, async () => {
            assert.equal((await second.ok("GET", `/api/ciphers/${id}`)).name, encrypted("before commit"));
            assert.equal(await revisionOf(second), revision);
            return (await hub.throughKeepAlive()).some(isEdit);
        });
        assert.equal(earlyNotification, false, "cipher edit was announced before COMMIT");
        await hub.through(isEdit);
        assert.equal((await second.ok("GET", `/api/ciphers/${id}`)).name, encrypted("after commit"));
        assert.ok((await revisionOf(second)) > revision);
    });

    test("personal import rolls back if reading its new revision fails", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "import-revision-read");
        const revision = await revisionOf(alice);
        const readRevision = /^SELECT "users"\."updated_at" FROM "users"/;
        const response = await interrupted(["fail", readRevision], () =>
            alice.call("POST", "/api/ciphers/import", importData(2)));
        assert.equal(response.status, 503);
        expectUnavailable(response);
        assert.equal((await sync(alice)).ciphers.length, 0);
        assert.equal(await revisionOf(alice), revision);
    });

    test("folder delete rolls back when its revision cannot be written", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "folder-rollback");
        const folder = await createFolder(alice, "rollback folder");
        const before = await revisionOf(alice);
        const result = await interrupted(["fail", REVISION, { always: true }], () =>
            alice.call("DELETE", `/api/folders/${folder.id}`));
        assert.equal(result.status, 503);
        assert.equal(await revisionOf(alice), before);
        assert.ok((await sync(alice)).folders.some(({ id }) => id === folder.id));
    });

    test("Sends", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const accessToken = async (send_id) => {
            const form = { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id };
            return (await recorder.call("anyone", "POST", "/identity/connect/token", { form })).body.access_token;
        };

        await t.test("delete of a file Send", async () => {
            const { url, sendResponse: send } = await alice.ok("POST", "/api/sends/file/v2", fileSendData(recorder));
            assert.equal((await alice.upload(`/api${url}`, encrypted("file"), fileContent)).status, 200);
            const token = await accessToken(send.accessId);
            const granted = await recorder.call("anyone", "POST", `/api/sends/access/file/${send.file.id}`, { token });
            const download = async () => (await recorder.call("anyone", "GET", granted.body.url)).body;
            assert.equal(await download(), fileContent);
            const { status } = await interrupted(["cut", deleteFrom("sends")], () =>
                alice.call("DELETE", `/api/sends/${send.id}`),
            );
            assert.equal(status, 503);
            const state = {
                listed: (await sync(alice)).sends.length === 1,
                file: (await download()) === fileContent,
            };
            leaves("file Send delete, interrupted", state, {
                current: { listed: true, file: false },
                target: { listed: true, file: true },
            });
        });

        await t.test("the only access to a text Send", async () => {
            const send = await alice.ok("POST", "/api/sends", sendData(recorder, { maxAccessCount: 1 }));
            const token = await accessToken(send.accessId);
            const access = () => recorder.call("anyone", "POST", "/api/sends/access", { token });
            const failed = await interrupted(["fail", REVISION], access);
            assert.equal(failed.status, 503);
            assert.equal((await alice.ok("GET", `/api/sends/${send.id}`)).accessCount, 0);
            const { status } = await interrupted(["cut-after", /\bUPDATE "sends"/, { completed: "UPDATE 1" }], access);
            assert.equal(status, 503);
            // Losing the statement reply before COMMIT rolls back the entire access.
            assert.equal((await alice.ok("GET", `/api/sends/${send.id}`)).accessCount, 0);
            const lostCommit = await interrupted(["cut-after", COMMIT, { completed: "COMMIT" }], access);
            assert.equal(lostCommit.status, 503);
            // A lost commit acknowledgement is ambiguous and must not replay a one-use access.
            assert.equal((await alice.ok("GET", `/api/sends/${send.id}`)).accessCount, 1);
            assert.equal((await access()).status, 404);
        });
    });

    test("queries that fail", async (t) => {
        const { recorder, interrupted } = await start(t, { ORG_GROUPS_ENABLED: "true" });
        const alice = await signUp(recorder, "alice");
        const folder = await createFolder(alice, "folder");
        const item = await createItem(alice, "item", { folderId: folder.id, favorite: true });
        await createOrganization(alice);
        const before = await sync(alice);

        // The client replaces what it has by this
        const folders = ({ ciphers }) => ({ items: ciphers.length, folder: ciphers[0]?.folderId });
        const organizations = ({ profile }) => ({ organizations: profile.organizations.length });
        assert.deepEqual(folders(before), { items: 1, folder: folder.id });
        assert.deepEqual(organizations(before), { organizations: 1 });
        await t.test("folders of a sync", async () => {
            const answer = await interrupted(["fail", from("folders_ciphers")], () => alice.call("GET", "/api/sync"));
            leaves("sync, query failed", outcome(answer, folders), {
                current: { status: 200, items: 1, folder: null },
                target: "outage",
            });
        });
        await t.test("organizations of a sync", async () => {
            const fault = ["fail", from("users_organizations"), { always: true }];
            const answer = await interrupted(fault, () => alice.call("GET", "/api/sync"));
            leaves("sync, query failed", outcome(answer, organizations), {
                current: { status: 200, organizations: 0 },
                target: "outage",
            });
        });

        const original = { access: alice.token, refresh: alice.refreshToken, cache: before.ciphers };
        const request = () => alice.call("GET", "/api/sync?excludeDomains=true");
        for (const table of ["favorites", "archives", "attachments", "ciphers_collections", "users_collections",
            "organizations", "collections", "folders", "sends", "org_policies", "collections_groups"]) {
            await t.test(`authoritative sync read from ${table}`, async () => {
                const answer = await interrupted(["fail", from(table)], request);
                expectUnavailable(answer, `sync from ${table}`);
                for (const cohort of ["javascript", "android", "ios"]) {
                    const state = structuredClone(original);
                    applyClientResponse(cohort, state, "sync", answer);
                    assert.deepEqual(state, original);
                    const resumed = await request();
                    assert.equal(resumed.status, 200);
                    applyClientResponse(cohort, state, "sync", resumed);
                    assert.deepEqual(state, original);
                }
            });
        }
        await t.test("authoritative profile read", async () => {
            const answer = await interrupted(["fail", from("users_organizations")], () => alice.call("GET", "/api/accounts/profile"));
            expectUnavailable(answer, "profile memberships");
        });

        for (const [skip, label] of [[1, "accepted profile memberships"], [2, "cipher sync memberships"]]) {
            expectUnavailable(await interrupted(["fail", from("users_organizations"), { skip }], request), label);
        }
        expectUnavailable(await interrupted(["fail", from("twofactor")], () => alice.call("GET", "/api/accounts/profile")), "profile factor list");

        const single = (suffix = "") => alice.call("GET", `/api/ciphers/${item.id}${suffix}`);
        for (const [table, suffix] of [["ciphers", ""], ["folders_ciphers", ""], ["favorites", ""],
            ["attachments", ""], ["archives", ""], ["ciphers_collections", "/details"]]) {
            expectUnavailable(await interrupted(["fail", from(table)], () => single(suffix)), `single cipher from ${table}`);
        }
        const healthy = await single("/details");
        assert.equal(healthy.status, 200);
        assert.equal(healthy.body.folderId, folder.id);
        assert.equal(healthy.body.favorite, true);

        const error = ({ error }) => ({ error });
        for (const table of ["devices", "users"]) {
            await t.test(`${table} of an authenticated request`, async () => {
                const answer = await interrupted(["fail", from(table)], () => alice.call("GET", "/api/accounts/revision-date"));
                leaves("session, query failed", outcome(answer), { current: { status: 401 }, target: "outage" });
            });
            await t.test(`${table} of a refresh`, async () => {
                const answer = await interrupted(["fail", from(table)], () => alice.refresh());
                leaves("session, query failed", outcome(answer, error), {
                    current: { status: 400, error: "invalid_grant" },
                    target: "outage",
                });
            });
        }
        await t.test("account of a login", async () => {
            const answer = await interrupted(["fail", from("users")], () => alice.login());
            leaves("session, query failed", outcome(answer, ({ message }) => ({ message })), {
                current: { status: 400, message: "Username or password is incorrect. Try again" },
                target: "outage",
            });
        });
    });

    test("refresh that can't store its device", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        // It stores it twice. Each is tried again for a few seconds.
        for (const [which, skip, error] of [["first", 0, "invalid_grant"], ["second", 1, ""]]) {
            await t.test(`the ${which} time`, async () => {
                const fault = ["fail", into("devices"), { skip, always: true }];
                const answer = await interrupted(fault, () => alice.refresh());
                leaves("session, write failed", outcome(answer, ({ error }) => ({ error })), {
                    current: { status: 400, error },
                    target: "outage",
                });
                assert.equal((await alice.refresh()).status, 200, "the session is still there");
            });
        }
    });

    test("policy that can't be read", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const bob = await signUp(recorder, "bob");
        const org = await createOrganization(alice);
        const [id] = await join(alice, org.id, [], [bob]);
        // That members need a second factor. It revokes those that don't have one.
        const policy = { enabled: true, data: null };
        await alice.ok("PUT", `/api/organizations/${org.id}/policies/0`, { policy });
        const isMember = async () => (await sync(bob)).profile.organizations.length === 1;
        const restore = () => alice.call("PUT", `/api/organizations/${org.id}/users/${id}/restore`, {});
        assert.equal(await isMember(), false);
        assert.equal((await restore()).status, 400);
        assert.equal(await isMember(), false);

        expectUnavailable(await interrupted(["fail", from("twofactor")], restore), "factor list for member restore");
        assert.equal(await isMember(), false);
        const answer = await interrupted(["fail", /^SELECT .* FROM "org_policies" WHERE/s], restore);
        leaves("policy, query failed", { answer: outcome(answer), isMember: await isMember() }, {
            current: { answer: { status: 200 }, isMember: true },
            target: { answer: "outage", isMember: false },
        });
    });

    test("policy dependency reads must succeed before changing Single Organization", async (t) => {
        const { Mailbox } = await import("./authenticators.mjs");
        const mailbox = await Mailbox.open();
        t.after(() => mailbox.close());
        const { recorder, interrupted } = await start(t, {
            ...mailbox.env, ENFORCE_SINGLE_ORG_WITH_RESET_PW_POLICY: "true", EXPERIMENTAL_CUSTOM_ROLES: "true",
        });
        const owner = await signUp(recorder, "policy-owner");
        const org = await createOrganization(owner);
        const path = `/api/organizations/${org.id}/policies`;
        const set = (type, enabled, data = null) => owner.call("PUT", `${path}/${type}`, { policy: { enabled, data } });
        const findPolicy = /^SELECT .* FROM "org_policies" WHERE/s;
        const fillAssist = { rulesUrl: "https://example.test/rules" };
        const accountRecovery = { autoEnrollEnabled: false };
        await t.test("current policy read", async () => {
            expectUnavailable(await interrupted(["fail", findPolicy], () => set(3, true)), "current policy lookup");
        });
        assert.equal((await owner.ok("GET", `${path}/3`)).enabled, false);
        await t.test("dependency read before enabling Fill Assist", async () => {
            expectUnavailable(await interrupted(["fail", findPolicy, { skip: 1 }], () => set(22, true, fillAssist)), "Single Organization lookup for enabling Fill Assist");
        });
        await t.test("dependency read before enabling account recovery", async () => {
            expectUnavailable(await interrupted(["fail", findPolicy, { skip: 1 }], () => set(8, true, accountRecovery)), "Single Organization lookup for enabling account recovery");
        });
        assert.equal((await set(22, true, fillAssist)).status, 400);
        assert.equal((await set(8, true, accountRecovery)).status, 400);
        assert.equal((await set(3, true)).status, 200);
        assert.equal((await set(22, true, { rulesUrl: "https://example.test/rules" })).status, 200);
        assert.equal((await set(3, false)).status, 400);
        expectUnavailable(await interrupted(["fail", findPolicy, { skip: 1 }], () => set(3, false)), "Fill Assist dependency");
        assert.equal((await set(22, false)).status, 200);
        assert.equal((await set(8, true, { autoEnrollEnabled: false })).status, 200);
        assert.equal((await set(3, false)).status, 400);
        expectUnavailable(await interrupted(["fail", findPolicy, { skip: 2 }], () => set(3, false)), "password reset dependency");
        assert.equal((await owner.ok("GET", `${path}/3`)).enabled, true);

        const operator = await signUp(recorder, "recovery-operator");
        const target = await signUp(recorder, "recovery-target");
        await invite(owner, org.id, [], [operator.account.email, target.account.email]);
        const usersPath = `/api/organizations/${org.id}/users`;
        const { data: members } = await owner.ok("GET", usersPath);
        const operatorId = members.find(({ email }) => email === operator.account.email).id;
        const targetId = members.find(({ email }) => email === target.account.email).id;
        for (const id of [operatorId, targetId]) {
            assert.match(id, /^[a-f0-9-]+$/i);
            // Seed the accepted invitations of these synthetic users before confirming them.
            await sql(recorder.server, `UPDATE users_organizations SET status = 1 WHERE uuid = '${id}'`);
            await owner.ok("POST", `${usersPath}/${id}/confirm`, { key: encrypted("member key") });
        }
        await owner.ok("PUT", `${usersPath}/${operatorId}`, {
            type: 4, accessAll: false, groups: [], collections: [], permissions: { manageResetPassword: true },
        });
        const recovery = () => operator.call("GET", `${usersPath}/${targetId}/reset-password-details`);
        assert.equal((await recovery()).status, 200);
        expectUnavailable(await interrupted(["fail", /^SELECT COUNT\(\*\) FROM "users_organizations"/i], recovery), "password reset membership count");
    });

    test("ownership and single-organization policy checks require membership reads", async (t) => {
        const { recorder, interrupted } = await start(t);
        const owner = await signUp(recorder, "owner");
        const member = await signUp(recorder, "member");
        const org = await createOrganization(owner);
        await join(owner, org.id, [], [member]);
        const policy = { enabled: true, data: null };
        const setPolicy = (type) => owner.ok("PUT", `/api/organizations/${org.id}/policies/${type}`, { policy });
        const lookup = /^SELECT .* FROM "users_organizations" WHERE .*"org_uuid".*"status"/s;
        const personal = () => member.call("POST", "/api/ciphers", login("personal"));
        await setPolicy(3);
        await setPolicy(5);
        assert.equal((await personal()).status, 400);
        expectUnavailable(await interrupted(["fail", lookup], personal), "personal ownership membership");
        assert.equal((await sync(member)).ciphers.length, 0);

        const create = () => member.call("POST", "/api/organizations", organizationData(member));
        assert.equal((await create()).status, 400);
        expectUnavailable(await interrupted(["fail", from("org_policies")], create), "active Single Organization policy list");
        expectUnavailable(await interrupted(["fail", lookup], create), "single organization membership");
        assert.equal((await sync(member)).profile.organizations.length, 1);

        const other = await signUp(recorder, "other-owner");
        const target = await createOrganization(other);
        const independent = await signUp(recorder, "independent");
        await createOrganization(independent);
        const [restoring] = await join(other, target.id, [], [independent]);
        const countMemberships = /^SELECT COUNT\(\*\) FROM "users_organizations"/i;
        const enableSingleOrg = () => other.call("PUT", `/api/organizations/${target.id}/policies/3`, { policy });
        expectUnavailable(await interrupted(["fail", countMemberships], enableSingleOrg), "single organization enforcement count");
        await other.ok("PUT", `/api/organizations/${target.id}/users/${restoring}/revoke`, {});
        await other.ok("PUT", `/api/organizations/${target.id}/policies/3`, { policy });
        const restore = () => other.call("PUT", `/api/organizations/${target.id}/users/${restoring}/restore`, {});
        assert.equal((await restore()).status, 400);
        expectUnavailable(await interrupted(["fail", /^SELECT .* FROM "org_policies" WHERE/s, { skip: 1 }], restore), "single organization policy on restore");
        expectUnavailable(await interrupted(["fail", countMemberships], restore), "single organization membership count for restore");
        assert.equal((await sync(independent)).profile.organizations.length, 1);

        // Admins are exempt. Demoting one checks the count of their active memberships.
        const edit = (type) => other.call("PUT", `/api/organizations/${target.id}/users/${restoring}`, {
            type, accessAll: false, collections: [], groups: [], permissions: {},
        });
        assert.equal((await edit(1)).status, 200);
        assert.equal((await restore()).status, 200);
        assert.equal((await edit(2)).status, 400);
        expectUnavailable(await interrupted(["fail", countMemberships], () => edit(2)), "single organization membership count for member edits");
        const { data: members } = await other.ok("GET", `/api/organizations/${target.id}/users`);
        assert.equal(members.find(({ id }) => id === restoring).type, 1);
    });

    test("emergency contact that can't be read", async (t) => {
        const { recorder, interrupted } = await start(t);
        const grantors = [await signUp(recorder, "alice"), await signUp(recorder, "bob")];
        const [alice, bob] = grantors;
        const { email } = recorder.account("contact");
        for (const grantor of grantors) {
            await grantor.ok("POST", "/api/emergency-access/invite", { email, type: 0, waitTimeDays: 7 });
        }
        const list = (grantor) => grantor.call("GET", "/api/emergency-access/trusted");
        const count = ({ data }) => ({ contacts: data.length });
        for (const grantor of grantors) assert.deepEqual(outcome(await list(grantor), count), { status: 200, contacts: 1 });
        const revision = await revisionOf(bob);

        const answer = await interrupted(["fail", /^SELECT .* FROM "users" WHERE \("users"."email"/s], () => list(alice));
        const state = {
            answer: outcome(answer, count),
            invitations: [count((await list(alice)).body).contacts, count((await list(bob)).body).contacts],
            revisionOfBobMoved: (await revisionOf(bob)) !== revision,
        };
        leaves("emergency contacts, query failed", state, {
            // Listing the contacts of one account took back the invitations of both
            current: { answer: { status: 200, contacts: 0 }, invitations: [0, 0], revisionOfBobMoved: true },
            target: { answer: "outage", invitations: [1, 1], revisionOfBobMoved: false },
        });
    });

    test("cipher edits and delete commit their revisions at every statement boundary", async (t) => {
        const { recorder, proxy, interrupted } = await start(t, { ORG_GROUPS_ENABLED: "true", DATABASE_MAX_CONNS: "1", DATABASE_MIN_CONNS: "1" });
        const alice = await signUp(recorder, "db04-owner");
        const bob = await signUp(recorder, "db04-direct-and-group");
        const carol = await signUp(recorder, "db04-group-only");
        const org = await createOrganization(alice);
        const collections = await collectionsOf(alice, org.id);
        const [direct] = await join(alice, org.id, collections, [bob]);
        const [groupOnly] = await join(alice, org.id, [], [carol]);
        await alice.ok("POST", `/api/organizations/${org.id}/groups`, {
            name: "Overlapping recipient grants", externalId: null, users: [direct, groupOnly],
            collections: collections.map((id) => ({ id, readOnly: false, hidePasswords: false, manage: false })),
        });
        const folder = await createFolder(alice, "db04-delete-folder");
        const edit = (id, data) => alice.call("PUT", `/api/ciphers/${id}`, data);
        const deleteItem = (id) => alice.call("DELETE", `/api/ciphers/${id}`);
        const getItem = (id) => alice.call("GET", `/api/ciphers/${id}`);
        const exact = (sql) => new RegExp(`^${sql.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}$`);

        for (const [name, create, write, readers] of [
            ["own edit", () => createItem(alice, OLD), (id) => edit(id, login(NEW)), [alice]],
            ["shared edit", () => alice.ok("POST", "/api/ciphers/create", {
                cipher: login(OLD, { organizationId: org.id }), collectionIds: collections,
            }), (id) => edit(id, login(NEW, { organizationId: org.id })), [alice, bob, carol]],
            ["delete", () => createItem(alice, OLD, { folderId: folder.id, favorite: true }), deleteItem, [alice]],
        ]) {
            await t.test(name, async (t) => {
                const { id } = await create();
                const recorded = await proxy.record(async () => assert.equal((await write(id)).status, 200),
                    { connections: Boolean(process.env.VW_DB07_COMPARE_TAG) });
                if (process.env.VW_DB07_COMPARE_TAG) {
                    const init = recorded.filter(({ kind, sql }) => kind === "execute" &&
                        CONNECTION_INIT.test(sql));
                    t.diagnostic(`DB07_POOL_COMPARE ${JSON.stringify({ tag: process.env.VW_DB07_COMPARE_TAG, mutation: name,
                        initStatements: init.map(({ sql }) => sql), connects: recorded.filter(({ kind }) => kind === "connect").length })}`);
                }
                const trips = recorded.filter(({ kind, sql }) => kind === "execute" && !CONNECTION_INIT.test(sql));
                const commit = trips.findIndex(({ sql }) => COMMIT.test(sql));
                assert.ok(commit > 0, "a transaction was committed");
                const revision = trips.filter(({ sql }) => REVISION.test(sql));
                assert.equal(revision.length, 1);
                assert.equal(revision[0].result, `UPDATE ${readers.length}`);
                const readRevisions = () => Promise.all(readers.map(revisionOf));

                for (const [index, { sql, summary }] of trips.entries()) {
                    const skip = trips.slice(0, index).filter((trip) => trip.sql === sql).length;
                    await t.test(`cut before ${index}: ${summary}`, async () => {
                        const { id } = await create();
                        const before = await readRevisions();
                        await interrupted(["cut", exact(sql), { skip }], () => write(id));
                        const item = await getItem(id);
                        const after = await readRevisions();
                        if (index <= commit) {
                            assert.equal(item.body.name, encrypted(OLD));
                            if (name === "delete") {
                                assert.equal(item.body.folderId, folder.id);
                                assert.equal(item.body.favorite, true);
                            }
                            assert.deepEqual(after, before);
                        } else {
                            assert.equal(item.body.name, encrypted(NEW));
                            assert.ok(after.every((date, i) => date > before[i]));
                        }
                    });
                }

                const { id: committedId } = await create();
                const before = await readRevisions();
                await interrupted(["cut-after", COMMIT, { completed: "COMMIT" }], () => write(committedId));
                const item = await getItem(committedId);
                if (name === "delete") assert.equal(item.status, 400);
                else assert.equal(item.body.name, encrypted(NEW));
                assert.ok((await readRevisions()).every((date, index) => date > before[index]));
            });
        }
    });

    test("concurrent shared edits each advance the common recipients", async (t) => {
        const { recorder, proxy } = await start(t);
        const alice = await signUp(recorder, "db04-concurrent-owner");
        const bob = await signUp(recorder, "db04-concurrent-member");
        const { id: org } = await createOrganization(alice);
        const collections = await collectionsOf(alice, org);
        await join(alice, org, collections, [bob]);
        const create = () => alice.ok("POST", "/api/ciphers/create", {
            cipher: login(OLD, { organizationId: org }), collectionIds: collections,
        });
        const items = [await create(), await create()];
        await proxy.query(`UPDATE users SET updated_at = '2090-01-01' WHERE email IN ('${alice.account.email}', '${bob.account.email}')`);
        const before = await revisionOf(alice);
        assert.equal(await revisionOf(bob), before);
        await Promise.all(items.map(({ id }) => alice.ok("PUT", `/api/ciphers/${id}`, login(NEW, { organizationId: org }))));
        assert.equal(await revisionOf(alice), before + 2);
        assert.equal(await revisionOf(bob), before + 2);
    });

    test("rapid edits advance the millisecond revision even when the stored clock is ahead", async (t) => {
        const { recorder, proxy } = await start(t);
        const alice = await signUp(recorder, "db04-clock");
        const { id } = await createItem(alice, OLD);
        // An earlier writer's clock was ahead. All 60 updates must use the stored-time branch of the rule.
        await proxy.query(`UPDATE users SET updated_at = '2090-01-01 00:00:00.999999' WHERE email = '${alice.account.email}'`);
        let last = await revisionOf(alice);
        for (let n = 0; n < 60; n++) {
            await alice.ok("PUT", `/api/ciphers/${id}`, login(`rapid edit ${n}`));
            const revision = await revisionOf(alice);
            assert.equal(revision, last + 1);
            last = revision;
        }
        const second = await secondDevice(alice);
        const hub = await second.hub(t);
        await alice.ok("POST", "/api/ciphers/import", importData(1));
        const frames = await hub.through((message) => message[4]?.[0]?.Type === 5);
        assert.equal(Date.parse(frames.at(-1)[4][0].Payload.Date), await revisionOf(alice));
    });
});
