// What the notification hubs deliver to which connection.

import assert from "node:assert/strict";
import { test } from "node:test";

import {
    Hub,
    PASSWORD_HASH,
    Recorder,
    encrypted,
    matchesExpected,
    normalize,
    sharedServer,
    signUp,
    upgradeStatus,
} from "./lib.mjs";

const server = sharedServer();

const TYPE = { folderCreate: 7, logOut: 11, authRequest: 15, authRequestResponse: 16 };
const event = (message) => message[4][0];

const secureNote = (name, extra = {}) => ({
    type: 2,
    name: encrypted(name),
    notes: null,
    favorite: false,
    secureNote: { type: 0 },
    ...extra,
});

// Causes an event that is only used to tell that all the earlier ones have arrived, and returns those.
async function delivered(device, hubs) {
    const marker = await device.ok("POST", "/api/folders", { name: encrypted("marker") });
    const isMarker = (message) => event(message).Type === TYPE.folderCreate && event(message).Payload.Id === marker.id;
    return Promise.all(hubs.map(async (hub) => (await hub.through(isMarker)).slice(0, -1)));
}

// Runs changes one by one, and records what each of them sends to `hubs` before the next one is made. `watcher` is an
// account that gets the messages of `hubs`.
function observer(recorder, watcher, hubs) {
    const steps = [];
    const observe = async (change) => {
        const result = await change;
        // api.test.mjs covers the answers
        const { name, request, status } = recorder.calls.at(-1);
        const [messages, ...others] = await delivered(watcher, hubs);
        for (const other of others) assert.deepEqual(other, messages, "every device gets the same messages");
        steps.push({ change: `${name}: ${request} ${status}`, messages });
        return result;
    };
    return { steps, observe };
}

test("connecting to the hubs", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const hub = await alice.hub(t);
    const path = `${recorder.server.url}/notifications`;
    matchesExpected(t, "notifications.connect", {
        handshake: hub.handshake,
        "hub with a token": await upgradeStatus(`${path}/hub?access_token=${alice.token}`),
        "hub without a token": await upgradeStatus(`${path}/hub`),
        "hub with an invalid token": await upgradeStatus(`${path}/hub?access_token=invalid`),
        "anonymous hub": await upgradeStatus(`${path}/anonymous-hub?token=${crypto.randomUUID()}`),
    });
});

test("changes by one device reach every device of the account", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const second = recorder.device(alice.account, "second");
    await second.login();
    const bob = await signUp(recorder, "bob");
    const hubs = await Promise.all([alice.hub(t), second.hub(t)]);
    const bobsHub = await bob.hub(t);
    const { steps, observe } = observer(recorder, alice, hubs);
    const folder = await observe(alice.ok("POST", "/api/folders", { name: encrypted("folder") }));
    await observe(alice.ok("PUT", `/api/folders/${folder.id}`, { name: encrypted("renamed folder") }));
    const created = await observe(alice.ok("POST", "/api/ciphers", secureNote("note")));
    const edited = await observe(alice.ok("PUT", `/api/ciphers/${created.id}`, secureNote("edited note")));
    const [update] = steps.at(-1).messages.map(event);
    assert.equal(update.Payload.RevisionDate, edited.revisionDate);
    assert.equal(update.ContextId, alice.id, "which lets the acting device ignore it");

    const reservation = await observe(
        alice.ok("POST", `/api/ciphers/${created.id}/attachment/v2`, {
            key: encrypted("attachment key"),
            fileName: encrypted("attachment name"),
            fileSize: 4,
        }),
    );
    assert.equal(steps.at(-1).messages.length, 1, "reserving an attachment tells the devices about it");
    await observe(alice.upload(`/api${reservation.url}`, encrypted("attachment name"), "file"));
    assert.deepEqual(steps.at(-1).messages, [], "uploading it doesn't");

    await observe(alice.ok("PUT", `/api/ciphers/${created.id}/delete`));
    await observe(alice.ok("PUT", `/api/ciphers/${created.id}/restore`));
    await observe(alice.ok("DELETE", `/api/ciphers/${created.id}`));
    await observe(alice.ok("DELETE", `/api/folders/${folder.id}`));
    const send = await observe(
        alice.ok("POST", "/api/sends", {
            type: 0,
            authType: 2,
            key: encrypted("Send key"),
            name: encrypted("Send"),
            text: { text: encrypted("text"), hidden: false },
            deletionDate: recorder.inOneWeek.toISOString(),
            disabled: false,
        }),
    );
    await observe(alice.ok("DELETE", `/api/sends/${send.id}`));
    await observe(alice.ok("PUT", "/api/settings/domains", { equivalentDomains: [["a.example", "b.example"]] }));

    assert.deepEqual(await delivered(bob, [bobsHub]), [[]], "another account gets none of them");
    matchesExpected(t, "notifications.account", normalize(steps, recorder));
});

test("changes to an organization's vault reach its members", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const bob = await signUp(recorder, "bob");
    const { steps, observe } = observer(recorder, bob, [await bob.hub(t)]);

    const org = await observe(
        alice.ok("POST", "/api/organizations", {
            name: "Synthetic organization",
            billingEmail: alice.account.email,
            collectionName: encrypted("collection"),
            key: encrypted("organization key"),
            planType: 0,
        }),
    );
    const { data: collections } = await alice.ok("GET", `/api/organizations/${org.id}/collections`);
    const collection = { id: collections[0].id, readOnly: false, hidePasswords: false, manage: false };
    await observe(
        alice.ok("POST", `/api/organizations/${org.id}/users/invite`, {
            emails: [bob.account.email],
            type: 2,
            collections: [collection],
        }),
    );
    const { data: members } = await alice.ok("GET", `/api/organizations/${org.id}/users`);
    const { id: member } = members.find(({ email }) => email === bob.account.email);
    const confirmation = { key: encrypted("key for bob") };
    await observe(alice.ok("POST", `/api/organizations/${org.id}/users/${member}/confirm`, confirmation));
    const cipher = await observe(
        alice.ok("POST", "/api/ciphers/create", {
            cipher: secureNote("shared note", { organizationId: org.id }),
            collectionIds: [collection.id],
        }),
    );
    const edit = secureNote("edited note", { organizationId: org.id });
    await observe(alice.ok("PUT", `/api/ciphers/${cipher.id}`, edit));
    await observe(alice.ok("DELETE", `/api/ciphers/${cipher.id}`));
    matchesExpected(t, "notifications.organization", normalize(steps, recorder));
});

test("login with device, through the anonymous hub", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const hub = await alice.hub(t);
    // The server only takes requests from a device it has seen before
    const requesting = recorder.device(alice.account, "second");
    await requesting.login();
    recorder.calls = [];

    const request = await recorder.call("anyone", "POST", "/api/auth-requests", {
        json: {
            email: alice.account.email,
            deviceIdentifier: requesting.id,
            publicKey: "a2V5",
            accessCode: "synthetic code",
            type: 0,
        },
    });
    const anonymous = await Hub.connect(t, `${recorder.server.url}/notifications/anonymous-hub?token=${request.body.id}`);
    await alice.ok("GET", "/api/auth-requests/pending");
    await alice.ok("PUT", `/api/auth-requests/${request.body.id}`, {
        deviceIdentifier: alice.id,
        key: encrypted("user key for the requesting device"),
        masterPasswordHash: null,
        requestApproved: true,
    });
    const response = `/api/auth-requests/${request.body.id}/response`;
    await recorder.call("anyone", "GET", `${response}?code=wrong`);
    await recorder.call("anyone", "GET", `${response}?code=synthetic%20code`);

    const messages = {
        "to the account": await hub.through((m) => event(m).Type === TYPE.authRequestResponse),
        "to the anonymous hub": [await anonymous.next()],
    };
    // The address depends on how the server is reached
    for (const { body } of recorder.calls) {
        for (const item of body.data ?? [body]) if (item.requestIpAddress) item.requestIpAddress = "<address>";
    }
    matchesExpected(t, "notifications.auth-request", normalize({ calls: recorder.calls, messages }, recorder));
});

test("ending all sessions logs every device out", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const second = recorder.device(alice.account, "second");
    await second.login();
    const hub = await second.hub(t);
    recorder.calls = [];

    await alice.ok("POST", "/api/accounts/security-stamp", { masterPasswordHash: PASSWORD_HASH });
    const messages = await hub.through((m) => event(m).Type === TYPE.logOut);
    await second.call("GET", "/api/accounts/profile");
    await second.refresh();
    matchesExpected(t, "notifications.logout", normalize({ calls: recorder.calls, messages }, recorder));
});
