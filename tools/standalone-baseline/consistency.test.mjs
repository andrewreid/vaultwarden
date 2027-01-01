// What is left behind when an operation is interrupted between two of its writes, as docs/ha/DB-01-consistency-boundaries.md
// lists them. A proxy between the server and PostgreSQL interrupts at a chosen statement, see pg-proxy.mjs.
//
// Each test states what the server leaves today and what it has to leave once the package named in `NOW` is done.
// A package that gets there changes its line in `NOW` from CURRENT to TARGET, and nothing else here.

import assert from "node:assert/strict";
import { before, describe, test } from "node:test";

import { PASSWORD_HASH, encrypted, signUp } from "./lib.mjs";
import {
    collectionsOf, createOrganization, fileContent, fileSendData, importData, join, login, migrate, needsPostgres,
    organizationData, sendData, startThroughProxy, sync,
} from "./through-proxy.mjs";

const CURRENT = "current";
const TARGET = "target";

const NOW = {
    "rotation, interrupted": CURRENT, // DB-05
    "rotation, item added meanwhile": CURRENT, // DB-05
    "password change, interrupted": CURRENT, // DB-05, which has to take it on: no package names it
    "item edit, interrupted": CURRENT, // DB-06
    "item delete, interrupted": CURRENT, // DB-06
    "organization creation, interrupted": CURRENT, // DB-06
    "collection access, interrupted": CURRENT, // DB-06
    "member removal, failed": CURRENT, // DB-06
    "member revocation, revision lost": CURRENT, // DB-04
    "import, revision lost": CURRENT, // DB-04
    "import, answer to the commit lost": CURRENT, // DB-04
    "sync between a revision and its data": CURRENT, // DB-04
    "file Send delete, interrupted": CURRENT, // FIL-03
    "sync, query failed": CURRENT, // IAM-04, which has to take it on: no package names it
    "session, query failed": CURRENT, // IAM-04
};

function leaves(name, state, states) {
    assert.notDeepEqual(states[CURRENT], states[TARGET]);
    assert.deepEqual(state, states[NOW[name]], `${name}: not what it leaves at the ${NOW[name]}`);
}

// The statements to interrupt
const into = (table) => new RegExp(`^INSERT INTO "${table}"`);
const from = (table) => new RegExp(`^SELECT .* FROM \\(*"${table}"`, "s");
const deleteFrom = (table) => new RegExp(`^DELETE\\s+FROM "${table}"`);
const REVISION = /^UPDATE "users" SET "updated_at"/;
const COMMIT = /^COMMIT/;

const LOG_OUT = 11;
const SYNC_ORG_KEYS = 6;
const FOLDER_CREATED = 7;

async function start(t) {
    const service = await startThroughProxy();
    t.after(service.stop);
    return {
        ...service,
        // Runs `action` with a fault, and returns its answer. The fault has to happen.
        async interrupted([mode, sql, options], action) {
            const fault = service.proxy.interrupt(mode, sql, options);
            try {
                return await action();
            } finally {
                service.proxy.clear();
                assert.ok(fault.fired, `no statement matched ${sql}`);
            }
        },
    };
}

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

    // An account with one of each, encrypted with the old key, and the request that replaces that key
    async function accountToRotate(recorder, name) {
        const device = await signUp(recorder, name);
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
                    ...{ passkeyUnlockData: [], deviceKeyUnlockData: [], v2UpgradeToken: null },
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

    // Which key everything is encrypted with, as a client finds it that logs in afterwards
    async function keysOf(device) {
        const client = device.recorder.device(device.account, "afterwards");
        const { status } = await client.login();
        const account = status === 200 ? OLD : NEW;
        if (account === NEW) assert.equal((await client.login(NEW_PASSWORD)).status, 200);
        const { profile, folders, sends, ciphers } = await sync(client);
        assert.equal(profile.key, encrypted(account === OLD ? "user key" : `account, ${NEW} key`));
        const items = ["first item", "second item"].map((label) =>
            ciphers.map(({ name }) => ageOf(name, label)).find(Boolean),
        );
        return { account, folder: ageOf(folders[0].name, "folder"), send: ageOf(sends[0].key, "Send"), items };
    }

    test("key rotation", async (t) => {
        const { recorder, interrupted } = await start(t);
        const nothing = { account: OLD, folder: OLD, send: OLD, items: [OLD, OLD], refresh: 200 };
        // In the order of the writes
        const stages = [
            ["before the Send", ["cut", into("sends")], { ...nothing, folder: NEW }],
            ["before the first item", ["cut", into("ciphers")], { ...nothing, folder: NEW, send: NEW }],
            [
                "before the second item",
                ["cut", into("ciphers"), { skip: 1 }],
                { ...nothing, folder: NEW, send: NEW, items: [NEW, OLD] },
            ],
            [
                "before the sessions end",
                ["cut", into("devices")],
                { ...nothing, folder: NEW, send: NEW, items: [NEW, NEW] },
            ],
            [
                // Nothing that is left can be read with the key that is left
                "before the account",
                ["cut", into("users")],
                { account: OLD, folder: NEW, send: NEW, items: [NEW, NEW], refresh: 400 },
            ],
        ];
        for (const [i, [stage, fault, current]] of stages.entries()) {
            await t.test(stage, async () => {
                const { device, rotate } = await accountToRotate(recorder, `rotation-${i}`);
                const { status } = await interrupted(fault, rotate);
                assert.ok(status >= 400);
                const state = { ...(await keysOf(device)), refresh: (await device.refresh()).status };
                leaves("rotation, interrupted", state, { current, target: nothing });
            });
        }
        await t.test("not interrupted", async () => {
            const { device, rotate } = await accountToRotate(recorder, "rotation");
            assert.equal((await rotate()).status, 200);
            assert.deepEqual(await keysOf(device), { account: NEW, folder: NEW, send: NEW, items: [NEW, NEW] });
        });
    });

    test("key rotation while another device adds an item", async (t) => {
        const { recorder, proxy } = await start(t);
        const { device, rotate } = await accountToRotate(recorder, "alice");
        const other = await secondDevice(device);
        const fault = proxy.interrupt("hold", into("users"));
        const rotation = rotate();
        await fault.held;
        const added = other.call("POST", "/api/ciphers", login(`added, ${OLD} key`));
        // At the target it may have to wait for the rotation. It doesn't today, so this doesn't take the time.
        let timer;
        await Promise.race([added, new Promise((resolve) => (timer = setTimeout(resolve, 3000)))]);
        clearTimeout(timer);
        proxy.clear();
        const answers = await Promise.all([rotation, added]);
        assert.ok(answers.some(({ status }) => status === 200));

        const { account } = await keysOf(device);
        const client = recorder.device(device.account, "reader");
        await client.login(account === OLD ? PASSWORD_HASH : NEW_PASSWORD);
        const { ciphers } = await sync(client);
        const readable = ciphers.every(({ name }) => name !== encrypted(`added, ${OLD} key`)) || account === OLD;
        leaves("rotation, item added meanwhile", { readable }, { current: { readable: false }, target: { readable: true } });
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
        assert.ok(status >= 400);
        assert.equal((await recorder.device(alice.account, "afterwards").login()).status, 200, "the password is the old one");
        const loggedOut = (await notified(hub, second)).includes(LOG_OUT);
        leaves(
            "password change, interrupted",
            { loggedOut, refresh: (await second.refresh()).status },
            { current: { loggedOut: true, refresh: 400 }, target: { loggedOut: false, refresh: 200 } },
        );
    });

    test("edit of an item with its folder, favorite and attachment", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const folders = { [OLD]: await createFolder(alice, OLD), [NEW]: await createFolder(alice, NEW) };
        const nothing = { revisionMoved: false, attachment: OLD, name: OLD, folder: OLD, favorite: false };
        const stages = [
            // The attachment already has the name and the key that belong to the edit
            ["before the item", ["cut", into("ciphers")], { ...nothing, revisionMoved: true, attachment: NEW }],
            [
                "between the folders",
                ["cut", into("folders_ciphers")],
                { revisionMoved: true, attachment: NEW, name: NEW, folder: null, favorite: false },
            ],
            [
                "before the favorite",
                ["cut", into("favorites")],
                { revisionMoved: true, attachment: NEW, name: NEW, folder: NEW, favorite: false },
            ],
        ];
        for (const [stage, fault, current] of stages) {
            await t.test(stage, async () => {
                const { id } = await createItem(alice, OLD, { folderId: folders[OLD].id });
                const { attachmentId } = await alice.ok("POST", `/api/ciphers/${id}/attachment/v2`, {
                    ...{ key: encrypted("key"), fileName: encrypted(OLD), fileSize: fileContent.length },
                });
                const revision = await revisionOf(alice);
                const { status } = await interrupted(fault, () =>
                    alice.call("PUT", `/api/ciphers/${id}`, {
                        ...login(NEW, { folderId: folders[NEW].id, favorite: true }),
                        attachments2: { [attachmentId]: { fileName: encrypted(NEW), key: encrypted("new key") } },
                    }),
                );
                assert.ok(status >= 400);
                const item = await alice.ok("GET", `/api/ciphers/${id}`);
                const age = (value) => [OLD, NEW].find((name) => value === encrypted(name));
                const state = {
                    revisionMoved: (await revisionOf(alice)) !== revision,
                    attachment: age(item.attachments[0].fileName),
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
        await alice.upload(`/api${reserved.url}`, "file", fileContent);
        const granted = await alice.ok("GET", `/api/ciphers/${id}/attachment/${reserved.attachmentId}`);
        const { status } = await interrupted(["cut", deleteFrom("ciphers")], () => alice.call("DELETE", `/api/ciphers/${id}`));
        assert.ok(status >= 400);
        const item = await alice.ok("GET", `/api/ciphers/${id}`);
        const state = {
            inFolder: item.folderId !== null,
            favorite: item.favorite,
            attachments: item.attachments?.length ?? 0,
            file: (await recorder.call("anyone", "GET", granted.url)).body === fileContent,
        };
        leaves("item delete, interrupted", state, {
            current: { inFolder: false, favorite: false, attachments: 0, file: false },
            target: { inFolder: true, favorite: true, attachments: 1, file: true },
        });
    });

    test("creation of an organization", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const { status } = await interrupted(["cut", into("collections")], () =>
            alice.call("POST", "/api/organizations", organizationData(alice)),
        );
        assert.ok(status >= 400);
        const { profile, collections } = await sync(alice);
        leaves(
            "organization creation, interrupted",
            { organizations: profile.organizations.length, collections: collections.length },
            { current: { organizations: 1, collections: 0 }, target: { organizations: 0, collections: 0 } },
        );
    });

    test("membership and access", async (t) => {
        const { recorder, interrupted } = await start(t);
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
            assert.ok(status >= 400);
            const seen = [];
            for (const member of members) seen.push((await sync(member)).collections.some((c) => c.name === name));
            leaves("collection access, interrupted", seen.filter(Boolean).length, { current: 1, target: 0 });
        });

        await t.test("removal that fails", async () => {
            const hub = await bob.hub(t);
            const { status } = await interrupted(["fail", deleteFrom("users_organizations")], () =>
                alice.call("DELETE", `/api/organizations/${org.id}/users/${ids[0]}`),
            );
            assert.ok(status >= 400);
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
            leaves("import, answer to the commit lost", await importThree(["cut-after", COMMIT]), {
                current: { ok: false, items: 3, revisionMoved: false },
                target: { ok: false, items: 3, revisionMoved: true },
            });
        });
    });

    test("sync between a revision and its data", async (t) => {
        const { recorder, proxy } = await start(t);
        const alice = await signUp(recorder, "alice");
        const second = await secondDevice(alice);
        const fault = proxy.interrupt("hold", into("folders"));
        const created = createFolder(alice, "folder");
        await fault.held;
        const lastSync = Date.now();
        const { folders } = await sync(second);
        proxy.clear();
        await created;
        assert.equal(folders.length, 0);
        // A client only syncs again when the revision is later than the start of its last sync, by its own clock. So at
        // the target the revision isn't only stored with the data, but also taken late enough.
        // https://github.com/bitwarden/clients/blob/e1ebafd5dabb73fd26bf9c61dc512d414ed8ca80/libs/common/src/platform/sync/default-sync.service.ts#L260-L280
        const syncsAgain = (await revisionOf(second)) > lastSync;
        leaves("sync between a revision and its data", { syncsAgain }, {
            current: { syncsAgain: false },
            target: { syncsAgain: true },
        });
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
            await alice.upload(`/api${url}`, encrypted("file"), fileContent);
            const token = await accessToken(send.accessId);
            const granted = await recorder.call("anyone", "POST", `/api/sends/access/file/${send.file.id}`, { token });
            const { status } = await interrupted(["cut", deleteFrom("sends")], () =>
                alice.call("DELETE", `/api/sends/${send.id}`),
            );
            assert.ok(status >= 400);
            const state = {
                listed: (await sync(alice)).sends.length === 1,
                file: (await recorder.call("anyone", "GET", granted.body.url)).body === fileContent,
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
            const { status } = await interrupted(["cut-after", /^UPDATE "sends"/], access);
            assert.ok(status >= 400);
            // Nobody saw it and nobody will. That is the side to fail on, so there is no other target.
            assert.equal((await alice.ok("GET", `/api/sends/${send.id}`)).accessCount, 1);
            assert.ok((await access()).status >= 400);
        });
    });

    test("queries that fail", async (t) => {
        const { recorder, interrupted } = await start(t);
        const alice = await signUp(recorder, "alice");
        const folder = await createFolder(alice, "folder");
        await createItem(alice, "item", { folderId: folder.id });
        await createOrganization(alice);
        const before = await sync(alice);
        assert.equal(before.ciphers[0].folderId, folder.id);
        assert.equal(before.profile.organizations.length, 1);
        const isOutage = ({ status }) => ({ isOutage: status >= 500 });
        const states = { current: { isOutage: false }, target: { isOutage: true } };

        // The client replaces what it has by this
        await t.test("folders of a sync", async () => {
            const answer = await interrupted(["fail", from("folders_ciphers")], () => alice.call("GET", "/api/sync"));
            leaves("sync, query failed", isOutage(answer), states);
            if (answer.status === 200) assert.equal(answer.body.ciphers[0].folderId, null);
        });
        await t.test("organizations of a sync", async () => {
            const fault = ["fail", from("users_organizations"), { always: true }];
            const answer = await interrupted(fault, () => alice.call("GET", "/api/sync"));
            leaves("sync, query failed", isOutage(answer), states);
            if (answer.status === 200) assert.equal(answer.body.profile.organizations.length, 0);
        });
        for (const table of ["devices", "users"]) {
            await t.test(`${table} of an authenticated request`, async () => {
                const answer = await interrupted(["fail", from(table)], () => alice.call("GET", "/api/accounts/revision-date"));
                leaves("session, query failed", isOutage(answer), states);
                if (answer.status < 500) assert.equal(answer.status, 401);
            });
            await t.test(`${table} of a refresh`, async () => {
                const answer = await interrupted(["fail", from(table)], () => alice.refresh());
                leaves("session, query failed", isOutage(answer), states);
                if (answer.status < 500) assert.equal(answer.body.error, "invalid_grant");
            });
        }
        await t.test("account of a login", async () => {
            const answer = await interrupted(["fail", from("users")], () => alice.login());
            leaves("session, query failed", isOutage(answer), states);
        });
    });
});
