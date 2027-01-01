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

const TYPE = { folderCreate: 7, syncOrgKeys: 6, logOut: 11, authRequest: 15, authRequestResponse: 16 };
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

// The requests and their status are enough here, api.test.mjs covers the answers
const requests = (recorder) => recorder.calls.map(({ name, request, status }) => `${name}: ${request} ${status}`);

test("connecting to the hubs", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const hub = await alice.hub();
    const path = `${recorder.server.url}/notifications`;
    matchesExpected(t, "notifications.connect", {
        handshake: hub.handshake,
        "hub with a token": await upgradeStatus(`${path}/hub?access_token=${alice.token}`),
        "hub without a token": await upgradeStatus(`${path}/hub`),
        "hub with an invalid token": await upgradeStatus(`${path}/hub?access_token=invalid`),
        "anonymous hub": await upgradeStatus(`${path}/anonymous-hub?token=${crypto.randomUUID()}`),
    });
    hub.close();
});

test("changes by one device reach every device of the account", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const second = recorder.device(alice.account, "second");
    await second.login();
    const bob = await signUp(recorder, "bob");
    const hubs = await Promise.all([alice.hub(), second.hub()]);
    const bobsHub = await bob.hub();
    recorder.calls = [];

    const folder = await alice.ok("POST", "/api/folders", { name: encrypted("folder") });
    await alice.ok("PUT", `/api/folders/${folder.id}`, { name: encrypted("renamed folder") });
    const created = await alice.ok("POST", "/api/ciphers", secureNote("note"));
    const edited = await alice.ok("PUT", `/api/ciphers/${created.id}`, secureNote("edited note"));
    const { url } = await alice.ok("POST", `/api/ciphers/${created.id}/attachment/v2`, {
        key: encrypted("attachment key"),
        fileName: encrypted("attachment name"),
        fileSize: 4,
    });
    await alice.upload(`/api${url}`, encrypted("attachment name"), "file");
    await alice.ok("PUT", `/api/ciphers/${created.id}/delete`);
    await alice.ok("PUT", `/api/ciphers/${created.id}/restore`);
    await alice.ok("DELETE", `/api/ciphers/${created.id}`);
    await alice.ok("DELETE", `/api/folders/${folder.id}`);
    const send = await alice.ok("POST", "/api/sends", {
        type: 0,
        authType: 2,
        key: encrypted("Send key"),
        name: encrypted("Send"),
        text: { text: encrypted("text"), hidden: false },
        deletionDate: new Date(Date.now() + 24 * 3600 * 1000).toISOString(),
        disabled: false,
    });
    await alice.ok("DELETE", `/api/sends/${send.id}`);
    await alice.ok("PUT", "/api/settings/domains", { equivalentDomains: [["a.example", "b.example"]] });
    const changes = requests(recorder);

    const [first, other] = await delivered(alice, hubs);
    assert.deepEqual(other, first, "both devices get the same messages, the acting one too");
    assert.deepEqual(await delivered(bob, [bobsHub]), [[]], "another account gets none of them");

    const update = other.find((m) => event(m).Type === 0);
    assert.equal(event(update).Payload.Id, created.id);
    assert.equal(event(update).Payload.RevisionDate, edited.revisionDate);
    assert.equal(event(update).ContextId, alice.id, "which lets the acting device ignore it");

    matchesExpected(t, "notifications.account", normalize({ changes, messages: other }, recorder));
    for (const hub of [...hubs, bobsHub]) hub.close();
});

test("changes to an organization's vault reach its members", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const bob = await signUp(recorder, "bob");
    const hub = await bob.hub();
    recorder.calls = [];

    const org = await alice.ok("POST", "/api/organizations", {
        name: "Synthetic organization",
        billingEmail: alice.account.email,
        collectionName: encrypted("collection"),
        key: encrypted("organization key"),
        planType: 0,
    });
    const { data: collections } = await alice.ok("GET", `/api/organizations/${org.id}/collections`);
    const collection = { id: collections[0].id, readOnly: false, hidePasswords: false, manage: false };
    await alice.ok("POST", `/api/organizations/${org.id}/users/invite`, {
        emails: [bob.account.email],
        type: 2,
        collections: [collection],
    });
    const { data: members } = await alice.ok("GET", `/api/organizations/${org.id}/users`);
    const { id: member } = members.find(({ email }) => email === bob.account.email);
    await alice.ok("POST", `/api/organizations/${org.id}/users/${member}/confirm`, { key: encrypted("key for bob") });
    const cipher = await alice.ok("POST", "/api/ciphers/create", {
        cipher: secureNote("shared note", { organizationId: org.id }),
        collectionIds: [collection.id],
    });
    await alice.ok("PUT", `/api/ciphers/${cipher.id}`, secureNote("edited note", { organizationId: org.id }));
    await alice.ok("DELETE", `/api/ciphers/${cipher.id}`);
    const changes = requests(recorder);

    const [messages] = await delivered(bob, [hub]);
    matchesExpected(t, "notifications.organization", normalize({ changes, messages }, recorder));
    hub.close();
});

test("login with device, through the anonymous hub", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const hub = await alice.hub();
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
    const anonymous = await Hub.connect(`${recorder.server.url}/notifications/anonymous-hub?token=${request.body.id}`);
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
    hub.close();
    anonymous.close();
});

test("ending all sessions logs every device out", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const second = recorder.device(alice.account, "second");
    await second.login();
    const hub = await second.hub();
    recorder.calls = [];

    await alice.ok("POST", "/api/accounts/security-stamp", { masterPasswordHash: PASSWORD_HASH });
    const messages = await hub.through((m) => event(m).Type === TYPE.logOut);
    await second.call("GET", "/api/accounts/profile");
    await second.refresh();
    matchesExpected(t, "notifications.logout", normalize({ calls: recorder.calls, messages }, recorder));
    hub.close();
});
