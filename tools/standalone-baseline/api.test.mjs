// What the API answers to the calls that every client makes.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Recorder, boundedFetch, encrypted, matchesExpected, normalize, sharedServer, signUp } from "./lib.mjs";

const server = sharedServer();

const login = (name, extra = {}) => ({
    type: 1,
    name: encrypted(name),
    notes: null,
    favorite: false,
    login: { username: encrypted(`${name} username`), password: encrypted(`${name} password`), uris: null, totp: null },
    ...extra,
});

const send = (recorder, name, extra = {}) => ({
    type: 0,
    authType: 2,
    key: encrypted(`${name} key`),
    name: encrypted(name),
    notes: null,
    text: { text: encrypted(`${name} text`), hidden: false },
    maxAccessCount: 2,
    deletionDate: recorder.inOneWeek.toISOString(),
    expirationDate: null,
    disabled: false,
    hideEmail: false,
    ...extra,
});

function check(t, name, recorder) {
    matchesExpected(t, `api.${name}`, normalize(recorder.calls, recorder));
}

test("server information", async (t) => {
    const recorder = new Recorder(await server());
    await recorder.call("anyone", "GET", "/alive");
    await recorder.call("anyone", "GET", "/api/config");
    await recorder.call("anyone", "GET", "/api/no-such-route");
    await recorder.call("anyone", "GET", "/api/sync");
    // What the server adds to every answer, other than to the icons and the web vault
    const response = await boundedFetch(`${recorder.server.url}/alive`);
    await response.text();
    const { headers } = response;
    const added = [
        ...["content-security-policy", "cross-origin-resource-policy", "permissions-policy", "referrer-policy"],
        ...["x-content-type-options", "x-frame-options", "x-robots-tag", "x-xss-protection"],
    ];
    matchesExpected(t, "api.headers", Object.fromEntries(added.map((header) => [header, headers.get(header)])));
    check(t, "server", recorder);
});

test("registration, login and refresh", async (t) => {
    const recorder = new Recorder(await server());
    const account = recorder.account("alice");
    const alice = recorder.device(account, "first");

    await alice.register();
    // A second registration of the same address
    const { body: token } = await alice.call("POST", "/identity/accounts/register/send-verification-email", account);
    await alice.call("POST", "/identity/accounts/register/finish", {
        ...{ email: account.email, emailVerificationToken: token, kdf: 0, kdfIterations: 600_000 },
        ...{ key: encrypted("user key"), masterPasswordHash: "another", masterPasswordHint: null },
        ...{ keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("private key") } },
    });
    await alice.call("POST", "/identity/accounts/prelogin", { email: account.email });
    await alice.call("POST", "/identity/accounts/prelogin/password", { email: account.email });

    await alice.login("wrong");
    await alice.login();
    await alice.call("GET", "/api/accounts/profile");
    await alice.call("GET", "/api/accounts/revision-date");
    await alice.refresh();
    await alice.call("GET", "/api/devices");
    await alice.refresh("not a token");
    await alice.call("GET", "/api/accounts/profile", undefined, { token: "not a token" });

    // The revision date is in milliseconds since the epoch
    const revision = recorder.calls.find(({ request }) => request.endsWith("revision-date"));
    assert.ok(Math.abs(revision.body - Date.now()) < 60_000);
    revision.body = "<milliseconds>";
    check(t, "login", recorder);
});

test("ciphers, folders and sync", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const second = recorder.device(alice.account, "second");
    await second.login();
    recorder.calls = [];

    const folder = await alice.ok("POST", "/api/folders", { name: encrypted("folder") });
    await alice.ok("PUT", `/api/folders/${folder.id}`, { name: encrypted("renamed folder") });
    const created = await alice.ok("POST", "/api/ciphers", login("login", { folderId: folder.id }));
    const edited = await alice.ok("PUT", `/api/ciphers/${created.id}`, {
        ...login("edited login", { folderId: folder.id, favorite: true }),
        lastKnownRevisionDate: created.revisionDate,
    });
    // An edit of a copy that is a day old
    await alice.call("PUT", `/api/ciphers/${created.id}`, {
        ...login("conflicting login"),
        lastKnownRevisionDate: new Date(Date.parse(created.revisionDate) - 24 * 3600 * 1000).toISOString(),
    });
    const synced = await second.ok("GET", "/api/sync?excludeDomains=true");
    assert.equal(synced.ciphers[0].revisionDate, edited.revisionDate, "every database keeps the microseconds");

    await alice.ok("PUT", `/api/ciphers/${created.id}/delete`);
    await second.ok("GET", `/api/ciphers/${created.id}`);
    await alice.ok("PUT", `/api/ciphers/${created.id}/restore`);
    await alice.ok("DELETE", `/api/folders/${folder.id}`);
    await alice.ok("DELETE", `/api/ciphers/${created.id}`);
    await second.call("GET", `/api/ciphers/${created.id}`);
    await second.ok("GET", "/api/sync?excludeDomains=true");
    check(t, "vault", recorder);
});

test("attachments", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const { id } = await alice.ok("POST", "/api/ciphers", login("login"));
    recorder.calls = [];

    const content = "synthetic encrypted attachment";
    const reserve = () =>
        alice.ok("POST", `/api/ciphers/${id}/attachment/v2`, {
            key: encrypted("attachment key"),
            fileName: encrypted("attachment name"),
            fileSize: content.length,
        });
    const { url, attachmentId } = await reserve();
    // Reserved, not uploaded yet
    const reserved = await alice.ok("GET", `/api/ciphers/${id}/attachment/${attachmentId}`);
    await recorder.call("anyone", "GET", reserved.url);
    await alice.upload(`/api${url}`, encrypted("attachment name"), content);
    const uploaded = await alice.ok("GET", `/api/ciphers/${id}/attachment/${attachmentId}`);
    const download = await recorder.call("anyone", "GET", uploaded.url);
    assert.equal(download.body, content);
    await recorder.call("anyone", "GET", uploaded.url.replace(/token=.*/, "token=invalid"));
    await alice.ok("DELETE", `/api/ciphers/${id}/attachment/${attachmentId}`);
    await recorder.call("anyone", "GET", uploaded.url);
    check(t, "attachments", recorder);
});

test("Sends", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    recorder.calls = [];
    const accessToken = (accessId, extra) =>
        recorder.call("anyone", "POST", "/identity/connect/token", {
            form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: accessId, ...extra },
        });

    const text = await alice.ok("POST", "/api/sends", send(recorder, "text"));
    await alice.ok("PUT", `/api/sends/${text.id}`, send(recorder, "edited text"));
    const { body: granted } = await accessToken(text.accessId);
    // Two accesses are allowed
    for (let i = 0; i < 3; i++) await recorder.call("anyone", "POST", "/api/sends/access", { token: granted.access_token });

    const locked = await alice.ok("POST", "/api/sends", send(recorder, "locked", { authType: 1, password: "synthetic" }));
    await accessToken(locked.accessId);
    await accessToken(locked.accessId, { password_hash_b64: "wrong" });
    await accessToken(locked.accessId, { password_hash_b64: "synthetic" });

    const content = "synthetic encrypted Send";
    const fileName = encrypted("Send file name");
    const file = await alice.ok(
        "POST",
        "/api/sends/file/v2",
        send(recorder, "file", { type: 1, text: null, file: { fileName }, fileLength: content.length }),
    );
    await alice.upload(`/api${file.url}`, fileName, content);
    const { body: fileToken } = await accessToken(file.sendResponse.accessId);
    const access = await recorder.call("anyone", "POST", `/api/sends/access/file/${file.sendResponse.file.id}`, {
        token: fileToken.access_token,
    });
    const download = await recorder.call("anyone", "GET", access.body.url);
    assert.equal(download.body, content);

    await alice.ok("DELETE", `/api/sends/${text.id}`);
    await alice.call("GET", `/api/sends/${text.id}`);
    check(t, "sends", recorder);
});

test("organizations", async (t) => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const bob = await signUp(recorder, "bob");
    recorder.calls = [];

    const org = await alice.ok("POST", "/api/organizations", {
        name: "Synthetic organization",
        billingEmail: alice.account.email,
        collectionName: encrypted("collection"),
        key: encrypted("organization key"),
        keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("organization private key") },
        planType: 0,
    });
    const { data: collections } = await alice.ok("GET", `/api/organizations/${org.id}/collections`);
    const collectionIds = [collections[0].id];

    // Without mail, an existing account is accepted right away. Another one is once it registers.
    const invite = (account) =>
        alice.ok("POST", `/api/organizations/${org.id}/users/invite`, {
            emails: [account.email],
            type: 2,
            groups: [],
            collections: [{ id: collectionIds[0], readOnly: true, hidePasswords: false, manage: false }],
            permissions: {},
        });
    const members = async () => {
        const list = await alice.ok("GET", `/api/organizations/${org.id}/users`);
        list.data.sort((a, b) => a.email.localeCompare(b.email));
        return list.data;
    };
    const carol = recorder.device(recorder.account("carol"), "first");
    await invite(bob.account);
    await invite(carol.account);
    const bobsMembership = (await members()).find(({ email }) => email === bob.account.email);
    await carol.register();
    await members();

    const shared = await alice.ok("POST", "/api/ciphers/create", {
        cipher: login("shared login", { organizationId: org.id }),
        collectionIds,
    });
    await bob.call("GET", `/api/ciphers/${shared.id}`);
    await alice.ok("POST", `/api/organizations/${org.id}/users/${bobsMembership.id}/confirm`, {
        key: encrypted("organization key for bob"),
    });
    await bob.ok("GET", "/api/sync?excludeDomains=true");
    // A read-only member
    await bob.call("PUT", `/api/ciphers/${shared.id}`, login("bob's edit", { organizationId: org.id }));
    await bob.call("DELETE", `/api/organizations/${org.id}`, { masterPasswordHash: "irrelevant" });
    check(t, "organizations", recorder);
});
