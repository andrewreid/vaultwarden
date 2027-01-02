// How accounts log in, stay logged in, and get logged out. See docs/ha/IAM-01-authentication-state.md.
//
// The expectations list steps. A refusal is recorded with its complete answer, since clients decide from it whether to
// ask again or to log out. Of a success the names of its fields are recorded, and the values that the fixture is about:
// api.test.mjs has complete answers. The tokens of every login are used once.

import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { isDeepStrictEqual } from "node:util";

import { Authenticator, Mailbox, SigningKey, claims, totpCodes } from "./authenticators.mjs";
import { insert, sql, withLatin1Mysql } from "./database.mjs";
import {
    EXTERNAL_URL,
    Hub,
    PASSWORD_HASH,
    Recorder,
    Server,
    boundedFetch,
    encrypted,
    matchesExpected,
    normalize,
    sharedServer,
    signUp,
    until,
    upgradeStatus,
} from "./lib.mjs";
import { createOrganization, join as joinOrganization, migrate, needsPostgres, organizationData, startThroughProxy } from "./through-proxy.mjs";
import { expectUnavailable } from "./iam04-client.mjs";

const server = sharedServer();

const ownServer = { skip: EXTERNAL_URL && "needs to start the server itself" };
// These make SQL statements fail by changing the database behind the back of the server
const sqliteOnly = { skip: (EXTERNAL_URL || process.env.VW_BASELINE_DATABASE_URL) && "needs a SQLite database" };

const databaseUrl = process.env.VW_BASELINE_DATABASE_URL ?? "";
const mysqlBackend = databaseUrl.startsWith("mysql:");
const postgresBackend = databaseUrl.startsWith("postgresql:");

const PROVIDER = { authenticator: 0, email: 1, remember: 5, webauthn: 7, recovery: 8 };
const MESSAGE = { folderCreate: 7, logOut: 11 };
const OTHER_PASSWORD_HASH = Buffer.from("another synthetic master password").toString("base64");
const ACCESS_CODE = "synthetic code";
const secret = { masterPasswordHash: PASSWORD_HASH };

const fields = (body) => (body && typeof body === "object" ? Object.keys(body).sort().join(" ") : undefined);

// The steps of a fixture with their outcomes
class Steps {
    #steps = [];

    constructor(recorder) {
        this.recorder = recorder;
    }

    // Records the answer, where `success` returns what to keep of the values if it is one
    add(step, { status, body }, success = () => ({})) {
        // The pages of Rocket, which it also has as JSON for a client that asks for that
        const refusal = `${body}`.startsWith("<!DOCTYPE html>") ? `<default page for ${status}>` : body;
        this.#steps.push(status < 300 ? { step, status, fields: fields(body), ...success(body) } : { step, status, body: refusal });
        return body;
    }

    // Records something that isn't an answer
    note(step, value) {
        this.#steps.push({ step, value });
    }

    matches(t, name) {
        const masked = JSON.stringify(this.#steps)
            .replace(/Server time: [\d-]+ [\d:]+ UTC/g, "Server time: <now>")
            // The address depends on how the server is reached
            .replace(/IP: [\d.a-f:]+/g, "IP: <address>")
            .replace(/"challenge":"[\w-]+"/g, '"challenge":"<challenge>"')
            .replace(/"allowCredentials":\[\{"id":"[\w-]+"/g, '"allowCredentials":[{"id":"<credential>"');
        matchesExpected(t, `identity.${name}`, normalize(JSON.parse(masked), this.recorder));
    }
}

// A login only counts as one when the API takes its token
async function usable(device, answer) {
    if (answer.status === 200) {
        assert.ok(answer.body.refresh_token, "a login without a refresh token");
        const { status } = await device.call("GET", "/api/accounts/profile", undefined, { token: answer.body.access_token });
        assert.equal(status, 200, "the API refuses the token of a login");
    }
    return answer;
}

// Logs in with more than a password. Keeps the tokens when that succeeds.
async function login(device, extra = {}) {
    const answer = await device.tokenRequest({
        grant_type: "password",
        username: device.account.email,
        password: PASSWORD_HASH,
        scope: "api offline_access",
        client_id: "web",
        deviceType: "9",
        deviceIdentifier: device.id,
        deviceName: device.name,
        ...extra,
    });
    if (answer.status === 200) {
        device.token = answer.body.access_token;
        device.refreshToken = answer.body.refresh_token;
    }
    return usable(device, answer);
}

const second = (provider, code, extra) => ({ twoFactorProvider: provider, twoFactorToken: code, ...extra });
const remembered = ({ TwoFactorToken }) => ({ "remembers the device": Boolean(TwoFactorToken) });
const profile = (device) => device.call("GET", "/api/accounts/profile");

function assertRefused({ status, body }, message) {
    assert.equal(status, 400);
    assert.equal(body.message, message);
}

async function enableTotp(device) {
    const { authenticator, userVerificationToken } = await device.ok("POST", "/api/two-factor/get-authenticator", secret);
    const [first, ...codes] = await totpCodes(authenticator.key);
    await device.ok("PUT", "/api/two-factor/authenticator", { key: authenticator.key, token: first, userVerificationToken });
    return codes;
}

async function requestApproval(device, accessCode = ACCESS_CODE) {
    const { id } = await device.ok("POST", "/api/auth-requests", {
        email: device.account.email,
        deviceIdentifier: device.id,
        publicKey: "a2V5",
        accessCode,
        type: 0,
    }, { token: undefined });
    return id;
}

const answerRequest = (device, id, requestApproved) =>
    device.call("PUT", `/api/auth-requests/${id}`, {
        deviceIdentifier: device.id,
        key: encrypted("user key for the requesting device"),
        masterPasswordHash: null,
        requestApproved,
    });

const withRequest = (id, password = ACCESS_CODE) => ({ password, authRequest: id });
const approval = ({ requestApproved, publicKey, key }) => ({ requestApproved, publicKey, key });

const admin = (recorder, user, action) =>
    recorder.call("admin", "POST", `/admin/users/${user}/${action}`, { headers: { "Content-Type": "application/json" } });

// Runs `body` with a folder of its own, for what several servers share or what a test changes
async function withFolder(body) {
    const folder = mkdtempSync(join(tmpdir(), "vw-baseline-identity-"));
    try {
        await body(folder);
    } finally {
        rmSync(folder, { recursive: true, force: true });
    }
}

async function withServer(env, body) {
    const own = await Server.start(env);
    try {
        await body(own, new Recorder(own));
    } finally {
        await own.stop();
    }
}

test("refused password logins", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    steps.add("wrong password", await login(alice, { password: OTHER_PASSWORD_HASH }));
    const nobody = recorder.device(recorder.account("nobody"), "first");
    steps.add("unknown account", await login(nobody));
    const { account, id, name } = alice;
    steps.add(
        "a client that doesn't tell its version",
        await alice.call("POST", "/identity/connect/token", undefined, {
            token: undefined,
            headers: { "Bitwarden-Client-Version": "" },
            form: {
                grant_type: "password",
                username: account.email,
                password: PASSWORD_HASH,
                scope: "api offline_access",
                client_id: "web",
                deviceType: "9",
                deviceIdentifier: id,
                deviceName: name,
            },
        }),
    );
    steps.add("a form without what the grant needs", await alice.tokenRequest({ grant_type: "password" }));
    steps.add("an unknown grant", await alice.tokenRequest({ grant_type: "unknown" }));

    await enableTotp(alice);
    const fresh = recorder.device(alice.account, "fresh");
    steps.add("second factor required", await login(fresh));
    steps.add("wrong password, with a second factor", await login(fresh, { password: OTHER_PASSWORD_HASH }));
    steps.matches(t, "refused-logins");
});

test("a disabled account", ownServer, async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    steps.add("the admin disables it", await admin(recorder, id, "disable"));
    steps.add("wrong password", await login(alice, { password: OTHER_PASSWORD_HASH }));
    steps.add("right password", await login(alice));
    steps.add("API", await profile(alice));
    steps.add("refresh", await alice.refresh());
    steps.add("the admin enables it", await admin(recorder, id, "enable"));
    steps.add("refresh with the token from before", await alice.refresh());
    steps.add("right password again", await login(alice));
    steps.matches(t, "disabled");
});

test("TOTP codes and remembered devices", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const codes = await enableTotp(alice);
    const laptop = recorder.device(alice.account, "laptop");
    steps.add("a code that isn't a number", await login(laptop, second(PROVIDER.authenticator, "abcdef")));
    steps.add("a wrong code", await login(laptop, second(PROVIDER.authenticator, "0000000")));
    const first = await login(laptop, second(PROVIDER.authenticator, codes[0], { twoFactorRemember: 1 }));
    steps.add("a right code, remembering the device", first, remembered);
    const token = first.body.TwoFactorToken;
    steps.add("the same code again", await login(laptop, second(PROVIDER.authenticator, codes[0])));

    const remember = second(PROVIDER.remember, token);
    steps.add("the remember token", await login(laptop, remember), remembered);
    steps.add("the remember token again", await login(laptop, remember), remembered);
    const phone = recorder.device(alice.account, "phone");
    steps.add("the remember token on another device", await login(phone, remember));
    // One device can have several accounts
    const bob = await signUp(recorder, "bob");
    const [bobsCode] = await enableTotp(bob);
    const bobsLaptop = recorder.device(bob.account, "laptop");
    bobsLaptop.id = laptop.id;
    await login(bobsLaptop, second(PROVIDER.authenticator, bobsCode, { twoFactorRemember: 1 }));
    steps.add("the remember token with another account on the same device", await login(bobsLaptop, remember));
    steps.add("the remember token still, on its own device", await login(laptop, remember), remembered);
    steps.add("a wrong remember token", await login(laptop, second(PROVIDER.remember, "wrong")));
    steps.add("the right one after a wrong one", await login(laptop, remember));

    const again = await login(laptop, second(PROVIDER.authenticator, codes[1], { twoFactorRemember: 1 }));
    steps.add("the next code, remembering the device", again, remembered);
    await alice.ok("POST", "/api/accounts/security-stamp", secret);
    const forgotten = second(PROVIDER.remember, again.body.TwoFactorToken);
    steps.add("the remember token after all sessions were ended", await login(laptop, forgotten));
    steps.matches(t, "totp");
});

test("remembered-device proof is tied to its account, device, stored token and setting", ownServer, () =>
    withFolder(async (folder) => {
        const key = new SigningKey();
        const env = { RSA_KEY_FILENAME: join(folder, "key") };
        writeFileSync(join(folder, "key.pem"), key.pem);
        await withServer(env, async (own, recorder) => {
            const alice = await signUp(recorder, "alice");
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const [code] = await enableTotp(alice);
            const { body } = await login(alice, second(PROVIDER.authenticator, code, { twoFactorRemember: 1 }));
            const token = body.TwoFactorToken;
            const store = (value) => sql(own,
                `UPDATE devices SET twofactor_remember = '${value}' WHERE uuid = '${alice.id}' AND user_uuid = '${id}'`);
            const use = (value) => login(alice, second(PROVIDER.remember, value));
            const expectPrompt = ({ status, body }) => {
                assert.equal(status, 400);
                assert.equal(body.error, "invalid_grant");
                assert.ok(body.TwoFactorProviders2);
            };
            assert.equal((await use(token)).status, 200);

            for (const field of ["sub", "user_uuid"]) {
                const mismatched = key.reissue(token, { [field]: crypto.randomUUID() });
                await store(mismatched);
                expectPrompt(await use(mismatched));
            }
            const replacement = key.reissue(token, { exp: claims(token).exp + 1 });
            await store(replacement);
            assert.equal((await use(replacement)).status, 200);
            expectPrompt(await use(token));

            await store(token);
            await own.restart({ ...env, DISABLE_2FA_REMEMBER: "true" });
            expectPrompt(await use(token));
        });
    }),
);

test("the recovery code", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const [totp] = await enableTotp(alice);
    const { code } = await alice.ok("POST", "/api/two-factor/get-recover", secret);
    const phone = recorder.device(alice.account, "phone");
    await login(phone, second(PROVIDER.authenticator, totp));
    const session = { token: phone.token };
    steps.add("a wrong code", await login(phone, second(PROVIDER.recovery, "wrong")));
    steps.add("the right code", await login(phone, second(PROVIDER.recovery, code)), remembered);
    steps.add("a login without a second factor", await login(recorder.device(alice.account, "new")), remembered);
    steps.add("the sessions from before", await alice.call("GET", "/api/two-factor", undefined, session), ({ data }) => ({ data }));
    steps.matches(t, "recovery");
});

test("refresh tokens", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const original = alice.refreshToken;
    const answer = await alice.refresh();
    steps.add("refresh", answer);
    const inner = (token) => claims(token).device_token;
    steps.note("the refresh replaced what the token refers to", inner(original) !== inner(alice.refreshToken));
    steps.add("the original token again", await alice.refresh(original));
    steps.add("without a token", await alice.tokenRequest({ grant_type: "refresh_token", client_id: "web" }));
    steps.add("a malformed token", await alice.refresh("malformed"));
    steps.add("an access token", await alice.refresh(alice.token));
    const forged = new SigningKey().reissue(alice.refreshToken, {});
    steps.add("a token with the signature of another key", await alice.refresh(forged));

    await login(alice);
    steps.note("another login replaced what the token refers to", inner(original) !== inner(alice.refreshToken));
    steps.add("the original token after another login", await alice.refresh(original));
    steps.matches(t, "refresh");
});

test("expired tokens", ownServer, (t) =>
    withFolder(async (folder) => {
        const key = new SigningKey();
        writeFileSync(join(folder, "key.pem"), key.pem);
        await withServer({ RSA_KEY_FILENAME: join(folder, "key") }, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const now = Math.floor(Date.now() / 1000);
            const lifetime = (token) => claims(token).exp - claims(token).nbf;
            steps.note("lifetimes in seconds", { access: lifetime(alice.token), refresh: lifetime(alice.refreshToken) });
            steps.note("claims", {
                access: Object.keys(claims(alice.token)).sort(),
                refresh: Object.keys(claims(alice.refreshToken)).sort(),
            });

            const expired = (token) => key.reissue(token, { nbf: now - 7200, exp: now - 60 });
            const hub = (token) => upgradeStatus(`${own.url}/notifications/hub?access_token=${token}`);
            const withToken = (token) => alice.call("GET", "/api/accounts/profile", undefined, { token });
            steps.add("API with an access token that the key reissued", await withToken(key.reissue(alice.token, {})));
            steps.add("API with an expired access token", await withToken(expired(alice.token)));
            steps.note("hub with an expired access token", await hub(expired(alice.token)));
            const old = key.reissue(alice.token, { sstamp: crypto.randomUUID() });
            steps.add("API with the security stamp of before", await withToken(old));
            steps.note("hub with the security stamp of before", await hub(old));
            const elsewhere = key.reissue(alice.token, { device: crypto.randomUUID() });
            steps.add("API with a device that doesn't exist", await withToken(elsewhere));
            steps.note("hub with a device that doesn't exist", await hub(elsewhere));
            steps.add("refresh with an expired token", await alice.refresh(expired(alice.refreshToken)));
            const unknown = key.reissue(alice.refreshToken, { device_token: "unknown" });
            steps.add("refresh with a token that no device has", await alice.refresh(unknown));
            steps.matches(t, "expired");
        });
    }),
);

test("logging out", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const phone = recorder.device(alice.account, "phone");
    await phone.login();

    // The calls that clients have for it. None of them ends the session.
    steps.add("clearing the push token", await phone.call("PUT", `/api/devices/identifier/${phone.id}/clear-token`));
    steps.add("deactivating the device", await alice.call("POST", `/api/devices/${phone.id}/deactivate`));
    steps.add("deleting the device", await alice.call("DELETE", `/api/devices/${phone.id}`));
    steps.add("API after that", await profile(phone));
    steps.add("refresh after that", await phone.refresh());
    steps.matches(t, "logout");
});

const deviceKeys = {
    encryptedUserKey: encrypted("user key for the device"),
    encryptedPublicKey: encrypted("public key of the device"),
    encryptedPrivateKey: encrypted("private key of the device"),
};
const trust = (device) => device.ok("PUT", `/api/devices/${device.id}/keys`, deviceKeys);

// What the account has stored about `other`: nothing if it is gone
async function stored(device, other) {
    const { data } = await device.ok("GET", "/api/devices");
    const found = data.find(({ id }) => id === other.id);
    return found ? { isTrusted: found.isTrusted, encryptedUserKey: found.encryptedUserKey } : "nothing";
}

// What is left of each device after a change: its tokens, its open connection, its trust, and that it was remembered.
// `change` returns what logs in afterwards, if anything does. `prepare` runs before the other device logs in.
async function changeWithTwoDevices(t, steps, change, prepare = () => {}) {
    const { recorder } = steps;
    const alice = await signUp(recorder, "alice");
    const prepared = await prepare(alice);
    const codes = await enableTotp(alice);
    const phone = recorder.device(alice.account, "phone");
    const first = await login(phone, second(PROVIDER.authenticator, codes[0], { twoFactorRemember: 1 }));
    await trust(phone);
    const hub = await phone.hub(t);
    const hubUrl = `${recorder.server.url}/notifications/hub?access_token=${phone.token}`;
    const after = await change(alice, prepared);

    for (const [name, device] of Object.entries({ "the acting device": alice, "the other device": phone })) {
        steps.add(`API on ${name}`, await profile(device));
        steps.add(`passkeys on ${name}`, await device.call("GET", "/api/webauthn"));
        steps.add(`refresh on ${name}`, await device.refresh());
    }
    if (after) {
        const { password = PASSWORD_HASH, account = alice.account, secondFactor = true } = after;
        const fresh = recorder.device(account, "fresh");
        const code = secondFactor ? second(PROVIDER.authenticator, codes[1]) : {};
        assert.equal((await login(fresh, { password, ...code })).status, 200);
        // An event that is caused last, by a device that logs in after the change
        await fresh.ok("POST", "/api/folders", { name: encrypted("marker") });
        const messages = await hub.through((message) => message[4][0].Type === MESSAGE.folderCreate);
        steps.note("messages on the connection of the other device", messages.map((message) => message[4][0].Type));
        steps.note("what is stored of the other device", await stored(fresh, phone));
        if (secondFactor) {
            phone.account = account;
            const remember = second(PROVIDER.remember, first.body.TwoFactorToken);
            steps.add("login on the other device with its remember token", await login(phone, { password, ...remember }));
        }
    } else {
        const message = await hub.through((m) => m[4][0].Type === MESSAGE.logOut);
        steps.note("messages on the connection of the other device", message.map((m) => m[4][0].Type));
    }
    steps.note("a new connection with the old token of the other device", await upgradeStatus(hubUrl));
}

test("ending all sessions", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        steps.add("end all sessions", await alice.call("POST", "/api/accounts/security-stamp", secret));
        return {};
    });
    steps.matches(t, "security-stamp");
});

test("changing the master password", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        const change = {
            ...secret,
            masterPasswordHint: null,
            newMasterPasswordHash: OTHER_PASSWORD_HASH,
            key: encrypted("user key"),
        };
        steps.add("change the password", await alice.call("POST", "/api/accounts/password", change));
        return { password: OTHER_PASSWORD_HASH };
    });
    steps.matches(t, "password-change");
});

test("changing the KDF settings", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        const kdf = { kdfType: 0, iterations: 700_000 };
        const salt = alice.account.email;
        const change = {
            ...secret,
            authenticationData: { kdf, salt, masterPasswordAuthenticationHash: OTHER_PASSWORD_HASH },
            unlockData: { kdf, salt, masterKeyWrappedUserKey: encrypted("user key") },
        };
        steps.add("change the KDF settings", await alice.call("POST", "/api/accounts/kdf", change));
        return { password: OTHER_PASSWORD_HASH };
    });
    steps.matches(t, "kdf-change");
});

test("deleting the account", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        steps.add("delete the account", await alice.call("POST", "/api/accounts/delete", secret));
    });
    steps.matches(t, "account-deletion");
});

test("an admin ends the sessions of an account", ownServer, async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        const { id } = await alice.ok("GET", "/api/accounts/profile");
        steps.add("deauthorize", await admin(steps.recorder, id, "deauth"));
        return {};
    });
    steps.matches(t, "admin-deauthorization");
});

test("changing the email address", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    await changeWithTwoDevices(t, steps, async (alice) => {
        const account = steps.recorder.account("alice-moved");
        await alice.ok("POST", "/api/accounts/email-token", { ...secret, newEmail: account.email });
        const change = {
            ...secret,
            newEmail: account.email,
            newMasterPasswordHash: OTHER_PASSWORD_HASH,
            key: encrypted("user key"),
            // Only checked when the server sends mail
            token: "0",
        };
        steps.add("change the address", await alice.call("POST", "/api/accounts/email", change));
        return { password: OTHER_PASSWORD_HASH, account };
    });
    steps.matches(t, "email-change");
});

// Recovery needs mail, but without it a member joins without an invitation by mail
async function recoveredByOrganization(t, name, request, after) {
    const mailbox = await Mailbox.open();
    try {
        await withServer({}, async (own, recorder) => {
            const steps = new Steps(recorder);
            const prepare = async (alice) => {
                const owner = await signUp(recorder, "owner");
                const { id: org } = await createOrganization(owner);
                const [member] = await joinOrganization(owner, org, [], [alice]);
                await own.restart(mailbox.env);
                const { id } = await alice.ok("GET", "/api/accounts/profile");
                const organization = `/api/organizations/${org}`;
                const SINGLE_ORGANIZATION = 3;
                const RECOVERY = 8;
                for (const policy of [SINGLE_ORGANIZATION, RECOVERY]) {
                    await owner.ok("PUT", `${organization}/policies/${policy}`, { policy: { enabled: true, data: null } });
                }
                const enrolment = { ...secret, resetPasswordKey: encrypted("user key for the organization") };
                await alice.ok("PUT", `${organization}/users/${id}/reset-password-enrollment`, enrolment);
                return () => owner.call("PUT", `${organization}/users/${member}/recover-account`, request);
            };
            const change = async (alice, recover) => {
                steps.add("recover the account", await recover());
                return after;
            };
            await changeWithTwoDevices(t, steps, change, prepare);
            steps.matches(t, name);
        });
    } finally {
        mailbox.close();
    }
}

test("an organization removes the second factor of a member", ownServer, (t) =>
    recoveredByOrganization(t, "organization-recovery-second-factor", { resetTwoFactor: true }, { secondFactor: false }),
);

test("an organization resets the password of a member", ownServer, (t) => {
    const request = {
        resetMasterPassword: true,
        newMasterPasswordHash: OTHER_PASSWORD_HASH,
        key: encrypted("user key"),
    };
    return recoveredByOrganization(t, "organization-recovery-password", request, { password: OTHER_PASSWORD_HASH });
});

test("an emergency contact takes over the account", async (t) => {
    const steps = new Steps(new Recorder(await server()));
    const prepare = async (alice) => {
        const contact = await signUp(steps.recorder, "contact");
        const TAKEOVER = 1;
        const { email } = contact.account;
        await alice.ok("POST", "/api/emergency-access/invite", { email, type: TAKEOVER, waitTimeDays: 1 });
        const { data } = await alice.ok("GET", "/api/emergency-access/trusted");
        const access = `/api/emergency-access/${data[0].id}`;
        await alice.ok("POST", `${access}/confirm`, { key: encrypted("user key for the contact") });
        await contact.ok("POST", `${access}/initiate`);
        await alice.ok("POST", `${access}/approve`);
        const change = { newMasterPasswordHash: OTHER_PASSWORD_HASH, key: encrypted("user key") };
        return () => contact.call("POST", `${access}/password`, change);
    };
    const change = async (alice, takeOver) => {
        steps.add("take over", await takeOver());
        return { password: OTHER_PASSWORD_HASH, secondFactor: false };
    };
    await changeWithTwoDevices(t, steps, change, prepare);
    steps.matches(t, "emergency-takeover");
});

test("the trust of a device", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const phone = recorder.device(alice.account, "phone");
    await login(phone);
    const keys = `/api/devices/${phone.id}/keys`;
    steps.add("trusting another device", await alice.call("PUT", keys, deviceKeys));
    steps.add("trusting itself", await phone.call("PUT", keys, deviceKeys));
    steps.note("stored", await stored(alice, phone));
    await login(phone);
    await phone.refresh();
    steps.note("stored after a login and a refresh", await stored(alice, phone));
    steps.add("another device ends the trust", await alice.call("POST", "/api/devices/untrust", { devices: [phone.id] }));
    steps.note("stored after that", await stored(alice, phone));
    steps.add("API on the device after that", await profile(phone));
    steps.add("refresh on the device after that", await phone.refresh());
    steps.matches(t, "device-trust");
});

test("the personal API key", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    const { apiKey } = await alice.ok("POST", "/api/accounts/api-key", secret);
    await enableTotp(alice);
    const cli = recorder.device(alice.account, "cli");
    const withKey = (userId, key) => personalKeyLogin(cli, userId, key);
    // There is no refresh token among the fields of the answer, so all that it gives is the access token
    const withToken = ({ body }) => cli.call("GET", "/api/accounts/profile", undefined, { token: body.access_token });
    const whose = (body) => ({ "the same account": body.id === id });
    const first = await withKey(id, apiKey);
    steps.add("the key, with a second factor on the account", first);
    steps.add("API with its token", await withToken(first), whose);
    steps.add("a wrong key", await withKey(id, "wrong"));
    steps.add("an unknown account", await withKey(crypto.randomUUID(), apiKey));
    await alice.ok("POST", "/api/accounts/security-stamp", secret);
    steps.add("API with its token after all sessions were ended", await withToken(first), whose);
    const next = await withKey(id, apiKey);
    steps.add("the key after all sessions were ended", next);
    steps.add("API with the new token", await withToken(next), whose);
    steps.matches(t, "api-key");
});

const personalKeyLogin = (device, id, apiKey) => device.tokenRequest({
    grant_type: "client_credentials",
    client_id: `user.${id}`,
    client_secret: apiKey,
    scope: "api",
    deviceType: "8",
    deviceIdentifier: device.id,
    deviceName: device.name,
});

test("required new-device mail blocks personal API-key login when delivery fails", ownServer, async () => {
    const mailbox = await Mailbox.open();
    try {
        await withServer({ ...mailbox.env, REQUIRE_DEVICE_EMAIL: "true" }, async (_own, recorder) => {
            const alice = await signUp(recorder, "alice");
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const { apiKey } = await alice.ok("POST", "/api/accounts/api-key", secret);
            assert.equal((await personalKeyLogin(recorder.device(alice.account, "cli"), id, apiKey)).status, 200);
            mailbox.refuseMail();
            const another = recorder.device(alice.account, "another CLI");
            for (let attempt = 0; attempt < 2; attempt++) {
                expectUnavailable(await personalKeyLogin(another, id, apiKey), "required new-device email");
            }
            mailbox.acceptMail();
            assert.equal((await personalKeyLogin(another, id, apiKey)).status, 200);
        });
    } finally {
        mailbox.close();
    }
});

test("native login and refresh with SSO disabled and no identity provider", ownServer, async () => {
    const env = { SSO_ENABLED: "false", SSO_ONLY: "true", SSO_AUTHORITY: "http://127.0.0.1:1" };
    await withServer(env, async (_own, recorder) => {
        const alice = await signUp(recorder, "alice");
        const { id } = await alice.ok("GET", "/api/accounts/profile");
        const signedIn = await login(alice);
        assert.equal(signedIn.status, 200);
        const access = claims(signedIn.body.access_token);
        assert.equal(access.sub, id);
        assert.deepEqual(access.amr, ["Application"]);
        assert.deepEqual(access.scope, ["api", "offline_access"]);
        assert.equal(claims(signedIn.body.refresh_token).sub, "password");

        const renewed = await alice.tokenRequest({ grant_type: "refresh_token", client_id: "web", refresh_token: signedIn.body.refresh_token });
        assert.equal(renewed.status, 200);
        assert.equal(claims(renewed.body.refresh_token).sub, "password");
        assert.equal(claims(renewed.body.access_token).sub, id);
        await usable(alice, renewed);

        const unavailable = await alice.tokenRequest({ grant_type: "authorization_code" });
        assert.equal(unavailable.status, 400);
        assert.equal(unavailable.body.message, "SSO sign-in is not available");
    });
});

test("the organization API key issues an organization token without a device", async () => {
    const recorder = new Recorder(await server());
    const alice = await signUp(recorder, "alice");
    const { id: orgId } = await createOrganization(alice);
    const { apiKey } = await alice.ok("POST", `/api/organizations/${orgId}/api-key`, secret);
    const clientId = `organization.${orgId}`;
    const withKey = (client_secret) => alice.tokenRequest({
        grant_type: "client_credentials",
        client_id: clientId,
        client_secret,
        scope: "api.organization",
    });
    const { status, body } = await withKey(apiKey);
    assert.equal(status, 200);
    const { access_token, ...response } = body;
    assert.deepEqual(response, { expires_in: 3600, token_type: "Bearer", scope: "api.organization" });
    const token = claims(access_token);
    assert.equal(token.client_id, clientId);
    assert.equal(token.client_sub, orgId);
    assert.deepEqual(token.scope, ["api.organization"]);
    assert.equal(token.exp - token.nbf, response.expires_in);
    assert.equal((await alice.call("POST", "/api/public/organization/import", {
        groups: [], members: [], overwriteExisting: false,
    }, { token: access_token })).status, 200);
    const refused = await withKey("wrong");
    assert.equal(refused.status, 400);
    assert.equal(refused.body.message, "Incorrect client_secret");
});

test("login with device, from request to login", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const phone = recorder.device(alice.account, "phone");
    const ask = (device) =>
        device.call("POST", "/api/auth-requests", {
            email: device.account.email,
            deviceIdentifier: device.id,
            publicKey: "a2V5",
            accessCode: ACCESS_CODE,
            type: 0,
        }, { token: undefined });
    steps.add("a request by a device that never logged in", await ask(phone));
    steps.add("a request for an unknown account", await ask(recorder.device(recorder.account("nobody"), "first")));
    await phone.login();

    const id = await requestApproval(phone);
    const response = (code = ACCESS_CODE) =>
        phone.call("GET", `/api/auth-requests/${id}/response?code=${encodeURIComponent(code)}`, undefined, {
            token: undefined,
        });
    steps.add("login before the approval", await login(phone, withRequest(id)));
    steps.add("response before the approval", await response(), approval);
    const bob = await signUp(recorder, "bob");
    steps.add("approval by another account", await answerRequest(bob, id, true));
    steps.add("approval", await answerRequest(alice, id, true), approval);
    steps.add("a second approval", await answerRequest(alice, id, true));
    steps.add("response with a wrong access code", await response("wrong"));
    steps.add("response", await response(), approval);
    steps.add("response again", await response(), approval);
    steps.add("login with a wrong access code", await login(phone, withRequest(id, "wrong")));
    steps.add("login with the master password as the access code", await login(phone, withRequest(id, PASSWORD_HASH)));
    const approvedLogin = await login(phone, withRequest(id));
    steps.add("login", approvedLogin);
    assert.equal(claims(approvedLogin.body.refresh_token).sub, "password");
    steps.add("login again", await login(phone, withRequest(id)));
    steps.add("response after the login", await response(), approval);

    const denied = await requestApproval(phone);
    steps.add("denial", await answerRequest(alice, denied, false), approval);
    steps.add("login after the denial", await login(phone, withRequest(denied)));

    // The request names a device, but the login doesn't have to come from it
    const other = await requestApproval(phone);
    await answerRequest(alice, other, true);
    const tablet = recorder.device(alice.account, "tablet");
    steps.add("login on another device than the one that asked", await login(tablet, withRequest(other)));

    const [code] = await enableTotp(alice);
    const last = await requestApproval(phone);
    await answerRequest(alice, last, true);
    steps.add("login without the second factor", await login(phone, withRequest(last)));
    const both = { ...withRequest(last), ...second(PROVIDER.authenticator, code) };
    steps.add("login with the second factor", await login(phone, both), remembered);
    steps.matches(t, "auth-request");
});

async function enableEmailFactor(device, mailbox) {
    const { email } = device.account;
    const { userVerificationToken } = await device.ok("POST", "/api/two-factor/get-email", secret);
    await device.ok("POST", "/api/two-factor/send-email", { email, userVerificationToken });
    const token = await mailbox.code(email);
    await device.ok("PUT", "/api/two-factor/email", { email, token, userVerificationToken });
}

test("codes by email", ownServer, async (t) => {
    const mailbox = await Mailbox.open();
    try {
        await withServer(mailbox.env, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const { email } = alice.account;
            await enableEmailFactor(alice, mailbox);

            const laptop = recorder.device(alice.account, "laptop");
            const send = async () => {
                const request = { email, deviceIdentifier: laptop.id, ...secret };
                const answer = await laptop.call("POST", "/api/two-factor/send-email-login", request);
                return { answer, code: answer.status === 200 && (await mailbox.code(email)) };
            };
            const withCode = (code, extra) => login(laptop, second(PROVIDER.email, code, extra));
            steps.add("login", await login(laptop));
            steps.add("a code when none was sent", await withCode("000000"));
            const wrong = (code) => (code === "000000" ? "000001" : "000000");
            const sent = await send();
            steps.add("send a code", sent.answer);
            steps.add("a wrong code", await withCode(wrong(sent.code)));
            steps.add("the code", await withCode(sent.code, { twoFactorRemember: 1 }), remembered);
            steps.add("the code again", await withCode(sent.code));

            const replaced = await send();
            let latest = await send();
            // They are random, so they can be the same
            while (latest.code === replaced.code) latest = await send();
            steps.add("the first code of two", await withCode(replaced.code));
            steps.add("the last code of two", await withCode(latest.code), remembered);

            const guessed = await send();
            for (const attempt of [1, 2, 3]) {
                steps.add(`wrong code ${attempt}`, await withCode(wrong(guessed.code)));
            }
            steps.add("the code after three wrong ones", await withCode(guessed.code));

            const kept = await send();
            await own.restart(mailbox.env);
            steps.add("a code from before a restart", await withCode(kept.code), remembered);
            steps.matches(t, "email");
        });
    } finally {
        mailbox.close();
    }
});

test("invalid login identifiers are rejected uniformly and mail outages are retryable", ownServer, async (t) => {
    const mailbox = await Mailbox.open();
    try {
        await withServer({ ...mailbox.env, ORG_EVENTS_ENABLED: "true" }, async (own, recorder) => {
            const alice = await signUp(recorder, "alice");
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const known = alice.account.email;
            const unknown = recorder.account("unknown").email;
            const events = () => sql(own, `SELECT COUNT(*) FROM event WHERE user_uuid = '${id}'`);
            const invalidIdentifiers = ["device\0id"];
            if (databaseUrl) invalidIdentifiers.push("x".repeat(41));
            for (const deviceIdentifier of invalidIdentifiers) {
                const originalEvents = await events();
                const request = (email) => ({
                    json: { deviceIdentifier, email, accessCode: ACCESS_CODE, publicKey: "a2V5" },
                });
                const askApproval = (email) => recorder.call("anyone", "POST", "/api/auth-requests", request(email));
                const loggedIn = await askApproval(known);
                const absent = await askApproval(unknown);
                assertRefused(loggedIn, "AuthRequest doesn't exist");
                assert.equal(absent.status, loggedIn.status);
                assert.deepEqual(absent.body, loggedIn.body);

                const send = (email, extra) => recorder.call("anyone", "POST", "/api/two-factor/send-email-login", {
                    json: { email, ...extra },
                });
                for (const data of [{ deviceIdentifier }, { authRequestId: "x".repeat(37), authRequestAccessCode: ACCESS_CODE }]) {
                    const existing = await send(known, data);
                    const missing = await send(unknown, data);
                    assertRefused(existing, "Username or password is incorrect. Try again");
                    assert.equal(missing.status, existing.status);
                    assert.deepEqual(missing.body, existing.body);
                }
                assert.deepEqual(await events(), originalEvents);
            }

            const malformed = [known + "\0", unknown + "\0"];
            await t.test("approval rejects NUL in the email", async () => {
                const before = await events();
                for (const email of malformed) {
                    const approval = await alice.call("POST", "/api/auth-requests", {
                        email, deviceIdentifier: alice.id, accessCode: ACCESS_CODE, publicKey: "a2V5",
                    }, { token: undefined });
                    assertRefused(approval, "AuthRequest doesn't exist");
                }
                assert.deepEqual(await events(), before);
            });
            await t.test("email factor rejects NUL in the email", async () => {
                const before = await events();
                for (const email of malformed) {
                    const code = await alice.call("POST", "/api/two-factor/send-email-login", {
                        email, deviceIdentifier: alice.id, ...secret,
                    }, { token: undefined });
                    assertRefused(code, "Username or password is incorrect. Try again");
                }
                assert.deepEqual(await events(), before);
            });

            const failures = () => sql(own, `SELECT COUNT(*) FROM event WHERE user_uuid = '${id}' AND event_type = 1005`);
            const [before] = await failures();
            for (const invalid of ["x".repeat(37), "auth\0request"]) {
                assertRefused(await login(alice, withRequest(invalid)), "Auth request not found. Try again.");
            }
            assert.deepEqual(await failures(), [String(Number(before) + 2)]);
            const tooLong = mysqlBackend ? 37 : 41;
            if (databaseUrl) {
                assertRefused(await login(alice, { deviceIdentifier: "x".repeat(tooLong) }), "Error saving device");
            }
            assertRefused(await login(alice, { deviceIdentifier: "device\0id" }), "Error saving device");
            assertRefused(await login(alice, { username: known + "\0" }), "Username or password is incorrect. Try again");
            const prelogin = () => recorder.call("anyone", "POST", "/identity/accounts/prelogin", {
                json: { email: known + "\0" },
            });
            assert.equal((await prelogin()).status, 200);
            assert.deepEqual(await failures(), [String(Number(before) + 2)]);

            await enableEmailFactor(alice, mailbox);
            const sendCode = () => alice.call("POST", "/api/two-factor/send-email-login", { email: known, ...secret });
            mailbox.refuseMail();
            expectUnavailable(await sendCode(), "required second-factor email");
            mailbox.acceptMail();
            assert.equal((await sendCode()).status, 200);
            assert.equal((await login(alice, second(PROVIDER.email, await mailbox.code(known)))).status, 200);
        });
    } finally {
        mailbox.close();
    }
});

test("email second factor rejects an expired code", ownServer, async () => {
    const mailbox = await Mailbox.open();
    try {
        await withServer(mailbox.env, async (own, recorder) => {
            const alice = await signUp(recorder, "alice");
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            await enableEmailFactor(alice, mailbox);
            const device = recorder.device(alice.account, "second");
            const { email } = alice.account;
            await device.ok("POST", "/api/two-factor/send-email-login", { email, deviceIdentifier: device.id, ...secret });
            const code = await mailbox.code(email);
            const where = `WHERE user_uuid = '${id}' AND atype = ${PROVIDER.email}`;
            const [stored] = await sql(own, `SELECT data FROM twofactor ${where}`);
            const aged = { ...JSON.parse(stored), token_sent: 1 };
            await sql(own, `UPDATE twofactor SET data = '${JSON.stringify(aged)}' ${where}`);
            assertRefused(await login(device, second(PROVIDER.email, code)), "Token has expired");
        });
    } finally {
        mailbox.close();
    }
});

test("a security key as the second factor", ownServer, async (t) => {
    // WebAuthn needs a host name
    const env = { DOMAIN: "http://localhost" };
    await withServer(env, async (own, recorder) => {
        const steps = new Steps(recorder);
        const alice = await signUp(recorder, "alice");
        const authenticator = new Authenticator(env.DOMAIN);
        const { userVerificationToken } = await alice.ok("POST", "/api/two-factor/get-webauthn", secret);
        const { options } = await alice.ok("POST", "/api/two-factor/get-webauthn-challenge", { userVerificationToken });
        await alice.ok("PUT", "/api/two-factor/webauthn", {
            id: 1,
            name: "synthetic key",
            deviceResponse: authenticator.register(options),
            userVerificationToken,
        });

        const laptop = recorder.device(alice.account, "laptop");
        const challenge = async () => (await login(laptop)).body.TwoFactorProviders2[PROVIDER.webauthn];
        const signed = (answer) => login(laptop, second(PROVIDER.webauthn, JSON.stringify(answer)));
        steps.add("login", await login(laptop));
        const answer = authenticator.sign(await challenge());
        steps.add("the signed challenge", await signed(answer), remembered);
        steps.add("the signed challenge again", await signed(answer));

        // There is one challenge per account, not one per login
        const first = authenticator.sign(await challenge());
        const last = authenticator.sign(await challenge());
        steps.add("the first challenge of two", await signed(first));
        steps.add("the last challenge of two, after that", await signed(last));

        const kept = authenticator.sign(await challenge());
        await own.restart(env);
        steps.add("a challenge from before a restart", await signed(kept), remembered);
        steps.matches(t, "webauthn");
    });
});

const passkeyOptions = (recorder) => recorder.call("anyone", "GET", "/identity/accounts/webauthn/assertion-options");

const passkeyLogin = async (device, token, deviceResponse) =>
    usable(device, await device.tokenRequest({
        grant_type: "webauthn",
        token,
        deviceResponse: JSON.stringify(deviceResponse),
        scope: "api offline_access",
        client_id: "web",
        deviceType: "9",
        deviceIdentifier: device.id,
        deviceName: device.name,
    }));

async function createPasskey(device, origin, prf) {
    const authenticator = new Authenticator(origin);
    const { options, token } = await device.ok("POST", "/api/webauthn/attestation-options", secret);
    const deviceResponse = authenticator.register(options);
    await device.ok("POST", "/api/webauthn", { deviceResponse, name: "synthetic", token, supportsPrf: Boolean(prf), ...prf });
    return authenticator;
}

async function tryPasskey(device, authenticator) {
    const { body: challenge } = await passkeyOptions(device.recorder);
    return passkeyLogin(device, challenge.token, authenticator.sign(challenge.options));
}

test("a disabled account cannot use its passkey or personal API key", ownServer, () =>
    withServer({ DOMAIN: "http://localhost" }, async (_own, recorder) => {
        const alice = await signUp(recorder, "alice");
        const { id } = await alice.ok("GET", "/api/accounts/profile");
        const authenticator = await createPasskey(alice, "http://localhost");
        const { apiKey } = await alice.ok("POST", "/api/accounts/api-key", secret);
        assert.equal((await admin(recorder, id, "disable")).status, 200);
        const device = recorder.device(alice.account, "second");
        assertRefused(await tryPasskey(device, authenticator), "This user has been disabled");
        assertRefused(await personalKeyLogin(device, id, apiKey), "This user has been disabled (API key login)");
    }),
);

test("required email verification blocks password and passkey login", ownServer, async () => {
    const env = { DOMAIN: "http://localhost" };
    const mailbox = await Mailbox.open();
    try {
        await withServer(env, async (own, recorder) => {
            const alice = await signUp(recorder, "alice");
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const authenticator = await createPasskey(alice, env.DOMAIN);
            await sql(own, `UPDATE users SET verified_at = NULL WHERE uuid = '${id}'`);
            await own.restart({ ...env, ...mailbox.env, SIGNUPS_VERIFY: "true" });
            const device = recorder.device(alice.account, "second");
            const message = "Please verify your email before trying again.";
            assertRefused(await login(device), message);
            assertRefused(await tryPasskey(device, authenticator), message);
        });
    } finally {
        mailbox.close();
    }
});

test("password and passkey login enforce the organization two-step policy", ownServer, () =>
    withServer({ DOMAIN: "http://localhost" }, async (own, recorder) => {
        const owner = await signUp(recorder, "owner");
        const alice = await signUp(recorder, "alice");
        const bob = await signUp(recorder, "bob");
        const authenticator = await createPasskey(bob, "http://localhost");
        const { id: org } = await createOrganization(owner);
        const members = await joinOrganization(owner, org, [], [alice, bob]);
        const statuses = () => sql(own,
            `SELECT status FROM users_organizations WHERE uuid IN ('${members.join("','")}') ORDER BY status`);
        assert.deepEqual(await statuses(), ["2", "2"]);
        // Seed a confirmed membership left over from before the policy was enabled, for each grant.
        await insert(own, "org_policies", { uuid: crypto.randomUUID(), org_uuid: org, atype: 0, enabled: true, data: "null" });
        assert.equal((await login(recorder.device(alice.account, "second"))).status, 200);
        assert.deepEqual(await statuses(), ["-126", "2"]);
        assert.equal((await tryPasskey(recorder.device(bob.account, "second"), authenticator)).status, 200);
        assert.deepEqual(await statuses(), ["-126", "-126"]);
    }),
);

test("login with a passkey", ownServer, async (t) => {
    const env = { DOMAIN: "http://localhost" };
    await withServer(env, async (own, recorder) => {
        const steps = new Steps(recorder);
        const alice = await signUp(recorder, "alice");
        const authenticator = await createPasskey(alice, env.DOMAIN);
        await enableTotp(alice);

        const laptop = recorder.device(alice.account, "laptop");
        const { body: first } = await passkeyOptions(recorder);
        const answer = authenticator.sign(first.options);
        steps.note("lifetime of the challenge in seconds", claims(first.token).exp - claims(first.token).nbf);
        const loggedIn = await passkeyLogin(laptop, first.token, answer);
        steps.add("login, with a second factor on the account", loggedIn, remembered);
        assert.equal(claims(loggedIn.body.refresh_token).sub, "webauthn");
        steps.add("the same answer again", await passkeyLogin(laptop, first.token, answer));
        const stranger = new Authenticator(env.DOMAIN);
        stranger.register({ user: { id: Buffer.alloc(16, 1).toString("base64url") }, challenge: "" });
        const { body: unknown } = await passkeyOptions(recorder);
        steps.add("an unknown passkey", await passkeyLogin(laptop, unknown.token, stranger.sign(unknown.options)));
        steps.add("without a challenge", await passkeyLogin(laptop, "", answer));

        const { body: older } = await passkeyOptions(recorder);
        await until("the clock moves on", () => Date.now() > claims(older.token).issued_at);
        const { body: newer } = await passkeyOptions(recorder);
        const use = ({ options, token }) => passkeyLogin(laptop, token, authenticator.sign(options));
        steps.add("the newer of two challenges", await use(newer), remembered);
        steps.add("the older one after it", await use(older));

        const { body: kept } = await passkeyOptions(recorder);
        await own.restart(env);
        steps.add("a challenge from before a restart", await use(kept), remembered);
        steps.matches(t, "passkey");
    });
});

test("passkey login returns the credential's PRF unlock data", ownServer, async () => {
    const env = { DOMAIN: "http://localhost" };
    await withServer(env, async (_own, recorder) => {
        const alice = await signUp(recorder, "alice");
        const prf = {
            encryptedUserKey: `4.${Buffer.from("PRF user key").toString("base64")}`,
            encryptedPublicKey: encrypted("PRF public key"),
            encryptedPrivateKey: encrypted("PRF private key"),
        };
        const authenticator = await createPasskey(alice, env.DOMAIN, prf);
        const { body: challenge } = await passkeyOptions(recorder);
        const assertion = authenticator.sign(challenge.options);
        const laptop = recorder.device(alice.account, "laptop");
        const { status, body } = await passkeyLogin(laptop, challenge.token, assertion);
        assert.equal(status, 200);
        assert.deepEqual(body.UserDecryptionOptions.WebAuthnPrfOption, {
            CredentialId: assertion.id,
            EncryptedPrivateKey: prf.encryptedPrivateKey,
            EncryptedUserKey: prf.encryptedUserKey,
            Transports: [],
        });
    });
});

test("the login rate limit is kept in the process", ownServer, async (t) => {
    const env = { LOGIN_RATELIMIT_MAX_BURST: "3", LOGIN_RATELIMIT_SECONDS: "3600" };
    await withServer(env, async (own, recorder) => {
        const steps = new Steps(recorder);
        const nobody = recorder.device(recorder.account("nobody"), "first");
        const statuses = [];
        for (let i = 0; i < 3; i++) statuses.push((await login(nobody)).status);
        steps.note("the first attempts", statuses);
        steps.add("one more", await login(nobody));
        await own.restart(env);
        steps.note("after a restart", (await login(nobody)).status);
        steps.matches(t, "rate-limit");
    });
});

// Two processes that share the database and the signing key, which is all that they can share. This isn't a supported
// deployment. It shows which state a login leaves in the process that handled the previous step.
test("a login that continues on another process", ownServer, (t) =>
    withFolder(async (folder) => {
        const mailbox = await Mailbox.open();
        const env = {
            DOMAIN: "http://localhost",
            RSA_KEY_FILENAME: join(folder, "key"),
            DATABASE_URL: process.env.VW_BASELINE_DATABASE_URL ?? `sqlite://${join(folder, "db.sqlite3")}`,
            ...mailbox.env,
        };
        try {
            await withServer(env, (a, recorder) =>
                withServer(env, async (b) => {
                    const steps = new Steps(recorder);
                    const alice = await signUp(recorder, "alice");
                    // The same device with the same tokens, but on the other process
                    const on = (process, device) => {
                        const there = new Recorder(process);
                        there.suffix = recorder.suffix;
                        return Object.assign(there.device(device.account, device.name), {
                            id: device.id,
                            token: device.token,
                            refreshToken: device.refreshToken,
                        });
                    };
                    steps.add("API", await profile(on(b, alice)));
                    steps.add("refresh", await on(b, alice).refresh());

                    // Login with device: asked on one process, approved on the other
                    const phone = recorder.device(alice.account, "phone");
                    await phone.login();
                    const hub = await phone.hub(t);
                    const id = await requestApproval(phone);
                    const anonymousHub = `${a.url}/notifications/anonymous-hub?token=${id}`;
                    const anonymous = await Hub.connect(t, anonymousHub);
                    steps.add("approval", await answerRequest(on(b, alice), id, true), approval);
                    const response = `/api/auth-requests/${id}/response?code=${encodeURIComponent(ACCESS_CODE)}`;
                    steps.add("response to who asked", await phone.call("GET", response), approval);
                    steps.add("login with the approval", await login(phone, withRequest(id)));
                    // An approval on the process that has the connection is what ends the wait for one on the other
                    const local = await requestApproval(phone);
                    const marker = await Hub.connect(t, `${a.url}/notifications/anonymous-hub?token=${local}`);
                    await answerRequest(alice, local, true);
                    await marker.next();
                    steps.note("the approval reached who asked", anonymous.hasPendingFrame);

                    const authenticator = await createPasskey(alice, env.DOMAIN);
                    const { body: options } = await passkeyOptions(recorder);
                    const deviceResponse = authenticator.sign(options.options);
                    const passkey = (process) => passkeyLogin(on(process, phone), options.token, deviceResponse);
                    steps.add("a passkey challenge", await passkey(b), remembered);
                    steps.add("the same passkey challenge on the first process", await passkey(a));

                    const codes = await enableTotp(alice);
                    const code = (device) => login(device, second(PROVIDER.authenticator, codes[0], { twoFactorRemember: 1 }));
                    const there = on(b, phone);
                    const { TwoFactorToken } = steps.add("a TOTP code", await code(there), remembered);
                    steps.add("the same TOTP code on the first process", await code(phone));
                    const remember = second(PROVIDER.remember, TwoFactorToken);
                    steps.add("the remember token on the first process", await login(phone, remember), remembered);

                    steps.add("end all sessions", await on(b, alice).call("POST", "/api/accounts/security-stamp", secret));
                    steps.add("API on the first process", await profile(phone));
                    steps.add("refresh on the first process", await phone.refresh());
                    const fresh = recorder.device(alice.account, "fresh");
                    await login(fresh, second(PROVIDER.authenticator, codes[1]));
                    await fresh.ok("POST", "/api/folders", { name: encrypted("marker") });
                    const messages = await hub.through((message) => message[4][0].Type === MESSAGE.folderCreate);
                    const logouts = messages.filter((message) => message[4][0].Type === MESSAGE.logOut);
                    steps.note("logouts on the connection to the first process", logouts.length);
                    steps.matches(t, "two-processes");
                }),
            );
        } finally {
            mailbox.close();
        }
    }),
);

// A table that is renamed makes its statements fail, like a connection that is lost after it was taken from the pool.
test("what a failing database looks like to a client", sqliteOnly, (t) =>
    withFolder(async (folder) => {
        const { DatabaseSync } = await import("node:sqlite");
        const path = join(folder, "db.sqlite3");
        const env = {
            DOMAIN: "http://localhost",
            DATABASE_URL: `sqlite://${path}`,
            // So that a write that is blocked fails at once. The server still tries ten times.
            DATABASE_CONN_INIT: "PRAGMA busy_timeout = 0; PRAGMA synchronous = NORMAL;",
        };
        await withServer(env, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const phone = recorder.device(alice.account, "phone");
            await phone.login();
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const { apiKey } = await alice.ok("POST", "/api/accounts/api-key", secret);
            const authenticator = await createPasskey(alice, env.DOMAIN);
            const request = await requestApproval(phone);
            await answerRequest(alice, request, true);

            const db = new DatabaseSync(path);
            db.exec("PRAGMA legacy_alter_table = ON; PRAGMA busy_timeout = 5000");
            const without = async (table, body) => {
                db.exec(`ALTER TABLE ${table} RENAME TO unavailable`);
                try {
                    await body((step, answer) => {
                        expectUnavailable(answer, `without ${table}: ${step}`);
                        steps.add(`without ${table}: ${step}`, answer);
                    });
                } finally {
                    db.exec(`ALTER TABLE unavailable RENAME TO ${table}`);
                }
            };
            const knownDevice = () =>
                recorder.call("anyone", "GET", "/api/devices/knowndevice", {
                    headers: {
                        "X-Request-Email": Buffer.from(alice.account.email).toString("base64url"),
                        "X-Device-Identifier": alice.id,
                    },
                });
            const prelogin = () =>
                recorder.call("anyone", "POST", "/identity/accounts/prelogin", { json: { email: alice.account.email } });
            const passkey = async () => {
                const { body } = await passkeyOptions(recorder);
                return passkeyLogin(phone, body.token, authenticator.sign(body.options));
            };
            const key = () =>
                phone.tokenRequest({
                    grant_type: "client_credentials",
                    client_id: `user.${id}`,
                    client_secret: apiKey,
                    scope: "api",
                    deviceType: "9",
                    deviceIdentifier: phone.id,
                    deviceName: phone.name,
                });
            const response = `/api/auth-requests/${request}/response?code=${encodeURIComponent(ACCESS_CODE)}`;

            await without("users", async (add) => {
                add("login", await login(alice));
                add("login with the API key", await key());
                add("login with a passkey", await passkey());
                add("prelogin", await prelogin());
                add("API", await profile(alice));
                const savedAt = () => db.prepare("SELECT updated_at FROM devices WHERE uuid = ?").get(alice.id).updated_at;
                const before = savedAt();
                add("refresh", await alice.refresh());
                steps.note("without users: the refresh saved the device before it failed", savedAt() !== before);
            });
            await without("devices", async (add) => {
                add("login", await login(alice));
                add("API", await profile(alice));
                add("refresh", await alice.refresh());
                add("is this device known", await knownDevice());
            });
            await without("twofactor", async (add) => add("login", await login(alice)));
            await without("auth_requests", async (add) => {
                add("login with an approval", await login(phone, withRequest(request)));
                add("response to who asked", await phone.call("GET", response));
            });
            await without("webauthn_credentials", async (add) => add("login with a passkey", await passkey()));

            steps.add("with every table: API", await profile(alice));
            steps.add("with every table: refresh", await alice.refresh());

            db.exec("BEGIN IMMEDIATE");
            try {
                steps.add("without writes: API", await profile(alice));
                const answer = await alice.refresh();
                expectUnavailable(answer, "without writes: refresh");
                steps.add("without writes: refresh", answer);
            } finally {
                db.exec("ROLLBACK");
            }
            steps.add("with writes: refresh", await alice.refresh());

            const age = (minutes) =>
                db.exec(`UPDATE auth_requests SET creation_date = datetime('now', '-${minutes} minutes')`);
            age(6);
            steps.add("an approval after 6 minutes: response", await phone.call("GET", response), approval);
            steps.add("an approval after 6 minutes: login", await login(phone, withRequest(request)));
            db.close();
            steps.matches(t, "iam04-database-failures");
        });
    }),
);

test("authentication guards and grants fail closed on an unavailable SQL lookup", sqliteOnly, () =>
    withFolder(async (folder) => {
        const { DatabaseSync } = await import("node:sqlite");
        const path = join(folder, "db.sqlite3");
        await withServer({ DATABASE_URL: `sqlite://${path}`, ORG_GROUPS_ENABLED: "true" }, async (_own, recorder) => {
            const owner = await signUp(recorder, "outage-owner");
            const outsider = await signUp(recorder, "outage-outsider");
            const { id: org } = await createOrganization(owner);
            const orgPath = `/api/organizations/${org}`;
            const { data: [collection] } = await owner.ok("GET", `${orgPath}/collections`);
            const collectionPath = `${orgPath}/collections/${collection.id}`;
            const keys = organizationData(owner).keys;
            const { id: orgWithoutKeys } = await owner.ok("POST", "/api/organizations", {
                ...organizationData(owner), keys: undefined,
            });
            const { id: group } = await owner.ok("POST", `${orgPath}/groups`, {
                name: "outage group", collections: [], users: [],
            });
            const probes = [
                ["OrgMemberHeaders", "GET", `${orgPath}/billing/vnext/warnings`],
                ["OwnerHeaders", "GET", orgPath],
                ["AdminHeaders", "GET", `${orgPath}/users/keys/pending-v2-upgrades`],
                ["ManagePoliciesHeaders", "GET", `${orgPath}/policies/0`],
                ["ManageUsersHeaders", "GET", `${orgPath}/private-key`],
                ["ManageGroupsHeaders", "GET", `${orgPath}/groups/${group}/details`],
                ["ManageResetPasswordHeaders", "POST", `/api/organizations/${orgWithoutKeys}/keys`, keys],
                ["AccessEventLogsHeaders", "GET", `${orgPath}/events?start=2026-01-01&end=2026-01-02`],
                ["ManagerHeadersLoose", "GET", `${orgPath}/collections`],
                ["CollectionReadHeaders", "GET", `${collectionPath}/details`],
                ["CollectionUsersReadHeaders", "GET", `${collectionPath}/users`],
            ];
            const db = new DatabaseSync(path);
            db.exec("PRAGMA legacy_alter_table = ON; PRAGMA busy_timeout = 5000");
            const without = async (table, run) => {
                db.exec(`ALTER TABLE ${table} RENAME TO unavailable`);
                try {
                    await run();
                } finally {
                    db.exec(`ALTER TABLE unavailable RENAME TO ${table}`);
                }
            };
            try {
                for (const [name, method, url, body] of probes) {
                    assert.equal((await owner.call(method, url, body)).status, 200, name);
                    assert.equal((await outsider.call(method, url, body)).status, 401, name);
                }
                await without("users_organizations", async () => {
                    for (const [name, method, url, body] of probes) {
                        expectUnavailable(await owner.call(method, url, body), name);
                    }
                });
                await without("collections", async () => {
                    for (const [name, method, url, body] of probes.slice(-2)) {
                        expectUnavailable(await owner.call(method, url, body), name);
                    }
                    expectUnavailable(await owner.call("PUT", collectionPath, {}), "ManagerHeaders");
                    expectUnavailable(await owner.call("DELETE", collectionPath), "CollectionDeleteHeaders");
                });

                await joinOrganization(owner, org, [collection.id], [outsider]);
                for (const url of [`${orgPath}/private-key`, `${orgPath}/policies/0`, `${orgPath}/groups/${group}/details`]) {
                    assert.equal((await outsider.call("GET", url)).status, 403, "confirmed member without the permission");
                }
                assert.equal((await outsider.call("POST", `${orgPath}/keys`, keys)).status, 403);
                assert.equal((await outsider.call("GET", `${orgPath}/events?start=2026-01-01&end=2026-01-02`)).status, 404);
                assert.equal((await outsider.call("GET", `${orgPath}/collections`)).status, 401);
                await without("users_collections", async () => {
                    expectUnavailable(await owner.call("GET", `${collectionPath}/details`), "collection assignment lookup");
                    expectUnavailable(await outsider.call("GET", `${orgPath}/collections`), "loose manager assignment lookup");
                });

                const approvalRequest = () => owner.call("POST", "/api/auth-requests", {
                    email: owner.account.email, deviceIdentifier: owner.id, publicKey: "a2V5", accessCode: ACCESS_CODE,
                });
                const approvalId = (await approvalRequest()).body.id;
                assert.ok(approvalId);
                await without("devices", async () => expectUnavailable(await approvalRequest(), "approval device lookup"));
                await without("auth_requests", async () => {
                    expectUnavailable(await approvalRequest(), "approval creation");
                    expectUnavailable(await owner.call("GET", "/api/auth-requests/pending"), "pending approvals");
                    expectUnavailable(await owner.call("GET", `/api/auth-requests/${approvalId}`), "approval read");
                    expectUnavailable(await answerRequest(owner, approvalId, true), "approval authorization");
                });
                assert.equal((await owner.call("GET", `/api/auth-requests/${approvalId}`)).status, 200);

                const { apiKey } = await owner.ok("POST", `${orgPath}/api-key`, secret);
                const orgGrant = (key = apiKey) => owner.tokenRequest({
                    grant_type: "client_credentials", client_id: `organization.${org}`, client_secret: key, scope: "api.organization",
                });
                const grant = await orgGrant();
                assert.equal(grant.status, 200);
                assertRefused(await orgGrant("wrong-key"), "Incorrect client_secret");
                const directory = (token) => recorder.call("directory", "POST", "/api/public/organization/import", {
                    token, json: { groups: [], members: [], overwriteExisting: false },
                });
                assert.equal((await directory(grant.body.access_token)).status, 200);
                assert.equal((await directory("invalid-token")).status, 401);
                await without("organization_api_key", async () => {
                    expectUnavailable(await orgGrant(), "organization API-key grant");
                    expectUnavailable(await directory(grant.body.access_token), "PublicToken guard");
                });

                const send = await owner.ok("POST", "/api/sends", {
                    type: 0, authType: 2, key: encrypted("key"), name: encrypted("name"),
                    text: { text: encrypted("text"), hidden: false }, deletionDate: recorder.inOneWeek.toISOString(), disabled: false,
                });
                const sendGrant = () => owner.tokenRequest({
                    grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: send.accessId,
                });
                const sendToken = (await sendGrant()).body.access_token;
                const access = (token) => recorder.call("send", "POST", "/api/sends/access", { token });
                assert.equal((await access(sendToken)).status, 200);
                assert.equal((await access("invalid-send-token")).status, 401);
                await without("sends", async () => {
                    expectUnavailable(await sendGrant(), "Send access grant");
                    expectUnavailable(await access(sendToken), "SendHeaders and Send authority lookup");
                });
                assert.equal((await access(sendToken)).status, 200);

                await enableTotp(owner);
                const challenge = await login(owner);
                assert.equal(challenge.status, 400);
                assert.equal(challenge.body.error, "invalid_grant");
                await without("twofactor", async () => {
                    expectUnavailable(await login(owner), "second-factor requirement could not be read");
                });

                const { code } = await owner.ok("POST", "/api/two-factor/get-recover", secret);
                await without("org_policies", async () => {
                    expectUnavailable(await login(owner, second(PROVIDER.recovery, code)), "2FA recovery cannot verify policy");
                });
                assert.equal((await login(owner)).body.error, "invalid_grant", "the factor is still required");
                assert.equal((await login(owner, second(PROVIDER.recovery, code))).status, 200, "the recovery proof can still be used");
            } finally {
                db.close();
            }
        });
    }),
);

// With one connection, a request that keeps it leaves none for the others. Waiting for one is what fails then.
test("a pool without a free connection", sqliteOnly, (t) =>
    withFolder(async (folder) => {
        const { DatabaseSync } = await import("node:sqlite");
        const path = join(folder, "db.sqlite3");
        const env = {
            DATABASE_URL: `sqlite://${path}`,
            DATABASE_CONN_INIT: "PRAGMA busy_timeout = 0;",
            DISABLE_ADMIN_TOKEN: "false",
            ADMIN_TOKEN: "synthetic admin token",
            ...{ DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "1", DATABASE_TIMEOUT: "1" },
        };
        await withServer(env, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const phone = recorder.device(alice.account, "phone");
            await login(phone);
            const adminLogin = await boundedFetch(`${own.url}/admin`, {
                method: "POST", body: new URLSearchParams({ token: env.ADMIN_TOKEN }),
            });
            await adminLogin.text();
            const cookie = adminLogin.headers.get("set-cookie")?.split(";")[0];
            assert.match(cookie, /^VW_ADMIN=.+/);
            const adminUsers = () => boundedFetch(`${own.url}/admin/users`, { headers: { Cookie: cookie } });
            const db = new DatabaseSync(path);
            db.exec("PRAGMA busy_timeout = 5000; BEGIN IMMEDIATE");
            let held;
            try {
                // It repeats its write for some seconds, and keeps the connection meanwhile
                held = alice.refresh();
                const refused = await until("no connection is free", async () => {
                    const answer = await profile(phone);
                    return answer.status !== 200 && answer;
                });
                expectUnavailable(refused, "guard without a free connection");
                steps.add("API", refused);
                const otherGrants = ["password", "client_credentials", "authorization_code", "webauthn", "send_access"];
                const [refresh, ...poolFailures] = await Promise.all([
                    phone.refresh(),
                    ...otherGrants.map((grant_type) => phone.tokenRequest({ grant_type })),
                ]);
                expectUnavailable(refresh, "refresh without a free connection");
                steps.add("refresh", refresh);
                for (const [i, answer] of poolFailures.entries()) expectUnavailable(answer, otherGrants[i]);
                const adminOutage = await adminUsers();
                assert.equal(adminOutage.headers.get("set-cookie"), null, "pool failure preserves the admin cookie");
                expectUnavailable({
                    status: adminOutage.status, headers: Object.fromEntries(adminOutage.headers), body: await adminOutage.json(),
                }, "admin route without a free connection");
            } finally {
                db.exec("ROLLBACK");
                await held;
                db.close();
            }
            const adminRestored = await adminUsers();
            assert.equal(adminRestored.status, 200, "the original admin cookie is still usable");
            await adminRestored.text();
            steps.add("API once one is free", await profile(phone));
            steps.add("refresh once one is free", await phone.refresh());
            steps.matches(t, "iam04-pool-exhausted");
        });
    }),
);

// The server reads the device, and then writes all of it. Here, the sessions are ended between the two. A trigger plays
// that part: it runs when the server starts its write, so nothing depends on timing. Without the trigger this takes
// another request or another process that commits in that moment.
test("a refresh while the sessions are ended", sqliteOnly, (t) =>
    withFolder(async (folder) => {
        const { DatabaseSync } = await import("node:sqlite");
        const path = join(folder, "db.sqlite3");
        await withServer({ DATABASE_URL: `sqlite://${path}` }, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const db = new DatabaseSync(path);
            const stamp = crypto.randomUUID();
            db.exec(`
                PRAGMA busy_timeout = 5000;
                CREATE TABLE ending (pending INTEGER);
                INSERT INTO ending VALUES (1);
                CREATE TRIGGER ending BEFORE INSERT ON devices WHEN (SELECT pending FROM ending) BEGIN
                    UPDATE ending SET pending = 0;
                    DELETE FROM devices;
                    UPDATE users SET security_stamp = '${stamp}';
                END;
            `);
            const refreshed = await alice.refresh();
            steps.note("the sessions were ended", db.prepare("SELECT pending FROM ending").get().pending === 0);
            steps.add("refresh", refreshed);
            steps.note("the new token has the new security stamp", claims(alice.token).sstamp === stamp);
            steps.add("API with the new token", await profile(alice));
            steps.add("refresh again", await alice.refresh());
            db.close();
            steps.matches(t, "refresh-race");
        });
    }),
);


test("login and factor operations keep required SQL failures separate from best-effort events", needsPostgres, async (t) => {
    await migrate();
    const mailbox = await Mailbox.open();
    t.after(() => mailbox.close());
    const { proxy, recorder, stop } = await startThroughProxy({
        ...mailbox.env, DOMAIN: "http://localhost", ORG_EVENTS_ENABLED: "true",
        YUBICO_CLIENT_ID: "1", YUBICO_SECRET_KEY: Buffer.alloc(20, 1).toString("base64"),
        YUBICO_SERVER: "https://127.0.0.1:1",
    });
    t.after(stop);
    const alice = await signUp(recorder, "statement-failures");
    const newDevice = recorder.device(alice.account, "new device");
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    const count = (query) => sql(recorder.server, query);
    async function fail(statement, request, options) {
        const fault = proxy.interrupt("fail", statement, options);
        try {
            return await request();
        } finally {
            proxy.clear();
            assert.ok(fault.fired, `no statement matched ${statement}`);
        }
    }

    const byDevice = `WHERE uuid = '${newDevice.id}' AND user_uuid = '${id}'`;
    expectUnavailable(await fail(/^SELECT .* FROM "devices"/s, () => login(newDevice)), "login device lookup");
    assert.deepEqual(await count(`SELECT COUNT(*) FROM devices ${byDevice}`), ["0"]);
    const eventFailure = await fail(/^INSERT INTO "event"/, () => login(newDevice));
    assert.equal(eventFailure.status, 200);

    const authenticator = await createPasskey(alice, "http://localhost");
    const passkey = async () => {
        const { body } = await passkeyOptions(recorder);
        return passkeyLogin(newDevice, body.token, authenticator.sign(body.options));
    };
    expectUnavailable(await fail(/^SELECT .* FROM "twofactor" WHERE .*"atype" </s, passkey), "passkey factor list");

    const member = await signUp(recorder, "member");
    const [code] = await enableTotp(member);
    const memberDevice = recorder.device(member.account, "new TOTP device");
    const totp = () => login(memberDevice, second(PROVIDER.authenticator, code));
    const replay = /^SELECT .* FROM "twofactor" WHERE .*"atype" =/s;
    expectUnavailable(await fail(replay, totp), "TOTP replay state");
    assert.equal((await totp()).status, 200);
    const repeated = await totp();
    assert.equal(repeated.status, 400);

    const policy = /^SELECT .* FROM \("org_policies" INNER JOIN "users_organizations"/s;
    expectUnavailable(await fail(policy, () => login(alice)), "master password policy");
    assert.equal((await login(alice)).status, 200);

    const emailAccount = await signUp(recorder, "email");
    await enableEmailFactor(emailAccount, mailbox);
    const emailDevice = recorder.device(emailAccount.account, "pending");
    assert.equal((await login(emailDevice)).status, 400);
    const send = () => emailDevice.call("POST", "/api/two-factor/send-email-login", {
        email: emailAccount.account.email, deviceIdentifier: emailDevice.id,
    });
    expectUnavailable(await fail(/^SELECT .* FROM "twofactor_incomplete"/s, send), "pending email login");
    assert.equal((await send()).status, 200);
    assert.ok(await mailbox.code(emailAccount.account.email));

    const { randomUUID } = await import("node:crypto");
    const yubico = await signUp(recorder, "yubico");
    const yubicoId = (await yubico.ok("GET", "/api/accounts/profile")).id;
    const yubicoKey = "cccccccccccc";
    await insert(recorder.server, "twofactor", {
        uuid: randomUUID(), user_uuid: yubicoId, atype: 3, enabled: true,
        data: JSON.stringify({ keys: [yubicoKey], nfc: false }), last_used: 0,
    });
    expectUnavailable(await login(yubico, second(3, yubicoKey + "c".repeat(32))), "Yubico transport");
    assert.equal((await login(yubico, second(3, "v".repeat(44)))).status, 400);

    const { authenticator: data, userVerificationToken } = await member.ok("POST", "/api/two-factor/get-authenticator", secret);
    const remove = () => member.call("DELETE", "/api/two-factor/authenticator", { key: data.key, userVerificationToken });
    expectUnavailable(await fail(/^SELECT .* FROM \("users_organizations" INNER JOIN "org_policies"/s, remove), "factor removal policy");
    const memberProfile = await member.ok("GET", "/api/accounts/profile");
    assert.equal(memberProfile.twoFactorEnabled, true);
    assert.equal((await remove()).status, 200);
});


test("best-effort new-device mail waits for the device save", needsPostgres, async (t) => {
    await migrate();
    const mailbox = await Mailbox.open();
    t.after(() => mailbox.close());
    const { proxy, recorder, stop } = await startThroughProxy(mailbox.env);
    t.after(stop);
    const alice = await signUp(recorder, "notification");
    const device = recorder.device(alice.account, "iam-notice-specific-fixture");
    const sentToDevice = () => mailbox.deliveryCountFor(device.name);
    const fault = proxy.interrupt("fail", /^INSERT INTO "devices"/, { skip: 1, always: true });
    try {
        expectUnavailable(await login(device), "device save before best-effort notification");
        assert.equal(sentToDevice(), 0);
    } finally {
        proxy.clear();
    }
    assert.ok(fault.fired);
    assert.equal((await login(device)).status, 200);
    await until("the new-device notification is delivered", () => sentToDevice() === 1);
});

test("required device mail delivery does not mask final save failure", needsPostgres, async (t) => {
    await migrate();
    const mailbox = await Mailbox.open();
    t.after(() => mailbox.close());
    const { proxy, recorder, stop } = await startThroughProxy({ ...mailbox.env, REQUIRE_DEVICE_EMAIL: "true" });
    t.after(stop);
    const alice = await signUp(recorder, "required-notice");
    const device = recorder.device(alice.account, "iam-required-notice-fixture");
    const delivered = () => mailbox.deliveryCountFor(device.name);
    const fault = proxy.interrupt("fail", /^INSERT INTO "devices"/, { skip: 1, always: true });
    try {
        expectUnavailable(await login(device), "device save after required notification");
        assert.equal(delivered(), 1);
    } finally {
        proxy.clear();
    }
    assert.ok(fault.fired);
    assert.equal((await login(device)).status, 200);
    assert.equal(delivered(), 2);
});

test("required device mail does not block a different SQLite writer", sqliteOnly, async () => {
    const mailbox = await Mailbox.open();
    try {
        await withServer({ ...mailbox.env, REQUIRE_DEVICE_EMAIL: "true" }, async (_own, recorder) => {
            const alice = await signUp(recorder, "waiting-for-notice");
            const bob = await signUp(recorder, "other-writer");
            const device = recorder.device(alice.account, "new device");
            const hold = mailbox.holdDelivery();
            const pending = login(device);
            let deadline;
            try {
                await Promise.race([hold.arrived, pending.then(() => assert.fail("mail was not held"))]);
                const write = bob.call("POST", "/api/folders", { name: encrypted("unblocked write") });
                const limit = new Promise((_, reject) => {
                    deadline = setTimeout(() => reject(new Error("SQLite writer waited on mail")), 3000);
                });
                assert.equal((await Promise.race([write, limit])).status, 200);
            } finally {
                clearTimeout(deadline);
                hold.release();
                assert.equal((await pending).status, 200);
            }
        });
    } finally {
        mailbox.close();
    }
});

test("password login keeps previously supported device identifiers", ownServer, async () => {
    await withServer({}, async (_own, recorder) => {
        const alice = await signUp(recorder, "legacy-device-id");
        const allowed = ["", "a".repeat(36)];
        if (!mysqlBackend) allowed.push("b".repeat(38), "c".repeat(40));
        if (!databaseUrl) allowed.push("d".repeat(41));
        for (const deviceIdentifier of allowed) {
            const device = recorder.device(alice.account, "legacy device");
            assert.equal((await login(device, { deviceIdentifier })).status, 200, `register ${deviceIdentifier.length}`);
            assert.equal((await login(device, { deviceIdentifier })).status, 200, `return ${deviceIdentifier.length}`);
        }
    });
});

test("MySQL-family latin1 storage distinguishes permanent refusals from a lost connection", {
    skip: !mysqlBackend || Boolean(EXTERNAL_URL),
}, async () => withLatin1Mysql(async (url, query) => {
    await withServer({ DATABASE_URL: url, JOB_POLL_INTERVAL_MS: "0" }, async (_own, recorder) => {
        const alice = await signUp(recorder, "latin1");
        assert.deepEqual(await query("SELECT @@character_set_database"), ["latin1"]);
        const device = recorder.device(alice.account, "new device");
        const approval = (extra) => alice.call("POST", "/api/auth-requests", {
            email: alice.account.email, deviceIdentifier: alice.id, accessCode: ACCESS_CODE, publicKey: "a2V5",
            ...extra,
        }, { token: undefined });
        const errors = [
            ["device name", () => login(device, { deviceName: "Ключ" })],
            ["device identifier", () => login(device, { deviceIdentifier: "device🔑" })],
            ["approval code", () => approval({ accessCode: "Ключ" })],
            ["approval key", () => approval({ publicKey: "key🔑" })],
        ];
        for (const [label, run] of errors) {
            const answer = await run();
            assert.equal(answer.status, 500, label);
            assert.equal(answer.headers["retry-after"], undefined, label);
        }
        assert.equal((await profile(alice)).status, 200);

        const knownDevice = () => recorder.call("anyone", "GET", "/api/devices/knowndevice", {
            headers: {
                "X-Request-Email": Buffer.from(alice.account.email).toString("base64url"),
                "X-Device-Identifier": alice.id,
            },
        });
        const probes = [
            ["guard", () => profile(alice)],
            ["sync", () => alice.call("GET", "/api/sync")],
            ["login", () => login(device)],
            ["device approval lookup", () => approval({})],
            ["refresh", () => alice.refresh()],
            ["known device", knownDevice],
        ];
        const connectionId = async (predicate) => {
            const [id] = await query(`SELECT ID FROM information_schema.PROCESSLIST WHERE DB = DATABASE()
                AND ID <> CONNECTION_ID() AND COMMAND <> 'Sleep' AND (${predicate}) LIMIT 1`);
            return /^\d+$/.test(id) ? id : undefined;
        };
        for (const [label, run] of probes) {
            const marker = "iam04-owned-fixture";
            const holding = query(`LOCK TABLES devices WRITE; SELECT SLEEP(10), '${marker}'; UNLOCK TABLES`).catch(() => {});
            let wrapper;
            let request;
            try {
                wrapper = await until("the fixture holds the device table", () => connectionId(`INFO LIKE 'SELECT SLEEP(10), %' AND INFO LIKE '%${marker}%'`));
                request = run();
                const probe = await Promise.race([
                    until("the request is reading a device", () => connectionId("STATE LIKE '%metadata lock%' AND INFO LIKE '%devices%'")),
                    request.then(({ status }) => assert.fail(`${label} answered before its query was interrupted (${status})`)),
                ]);
                await query(`KILL CONNECTION ${probe}`);
                expectUnavailable(await request, `lost connection during ${label}`);
            } finally {
                if (wrapper) await query(`KILL CONNECTION ${wrapper}`).catch(() => {});
                await holding;
                if (request) await Promise.allSettled([request]);
            }
        }
        assert.equal((await profile(alice)).status, 200);
        assert.equal((await knownDevice()).status, 200);
    });
}));

test("concurrent factor removals enforce policy when the last provider goes away", needsPostgres, async (t) => {
    await migrate();
    const origin = "http://localhost";
    const { proxy, recorder, stop } = await startThroughProxy({ DOMAIN: origin, ORG_EVENTS_ENABLED: "true" });
    t.after(stop);
    const owner = await signUp(recorder, "factor-policy-owner");
    const member = await signUp(recorder, "concurrent-factor-removal");
    await enableTotp(member);

    const key = new Authenticator(origin);
    const { userVerificationToken: enrollment } = await member.ok("POST", "/api/two-factor/get-webauthn", secret);
    const { options } = await member.ok("POST", "/api/two-factor/get-webauthn-challenge", { userVerificationToken: enrollment });
    await member.ok("PUT", "/api/two-factor/webauthn", {
        id: 1, name: "synthetic key", deviceResponse: key.register(options), userVerificationToken: enrollment,
    });

    const organization = await createOrganization(owner);
    await joinOrganization(owner, organization.id, [], [member]);
    await owner.ok("PUT", `/api/organizations/${organization.id}/policies/0`, { policy: { enabled: true, data: null } });
    const profile = () => member.ok("GET", "/api/accounts/profile");
    const before = await profile();
    assert.equal(before.organizations.length, 1);
    const db = recorder.server;
    await sql(db, `UPDATE devices SET twofactor_remember = 'fixture-state' WHERE user_uuid = '${before.id}'`);
    assert.deepEqual(await sql(db, `SELECT twofactor_remember FROM devices WHERE uuid = '${member.id}'`), ["fixture-state"]);

    const totp = await member.ok("POST", "/api/two-factor/get-authenticator", secret);
    const webauthn = await member.ok("POST", "/api/two-factor/get-webauthn", secret);
    assert.match(before.id, /^[a-f0-9-]+$/i);
    await sql(db, `UPDATE twofactor SET data = jsonb_set(data::jsonb, '{0,migrated}', 'true')::text
        WHERE user_uuid = '${before.id}' AND atype = 7`);
    const removeWebauthn = () => member.call("DELETE", "/api/two-factor/webauthn", { id: 1, userVerificationToken: webauthn.userVerificationToken });
    const auditLookup = proxy.interrupt("fail", /^SELECT .* FROM "users_organizations" WHERE .*"user_uuid".*"status"/s);
    try {
        expectUnavailable(await removeWebauthn(), "audit membership lookup");
    } finally {
        proxy.clear();
    }
    assert.ok(auditLookup.fired);
    assert.equal((await profile()).twoFactorEnabled, true);
    assert.equal((await profile()).organizations.length, 1);
    assert.deepEqual(await sql(db, `SELECT twofactor_remember FROM devices WHERE uuid = '${member.id}'`), ["fixture-state"]);
    assert.deepEqual(await sql(db, `SELECT COUNT(*) FROM event WHERE user_uuid = '${before.id}' AND event_type = 1003`), ["0"]);
    const legacyLookup = proxy.interrupt("fail", /^SELECT .* FROM "twofactor" WHERE .*"atype" =/s, { skip: 1 });
    try {
        expectUnavailable(await removeWebauthn(), "legacy factor lookup");
        assert.equal((await profile()).twoFactorEnabled, true);
    } finally {
        proxy.clear();
    }
    assert.ok(legacyLookup.fired);
    const hold = proxy.interrupt("hold", /^SELECT .* FROM "twofactor" WHERE .*"atype" </s);
    const first = member.call("DELETE", "/api/two-factor/authenticator", {
        key: totp.authenticator.key, userVerificationToken: totp.userVerificationToken,
    });
    let second;
    try {
        await Promise.race([hold.held, first.then(() => assert.fail("first removal did not reach the factor list"))]);
        second = removeWebauthn();
        await until("second removal is waiting for the membership fence", async () => {
            const [waiting] = await sql(recorder.server, `SELECT COUNT(*) FROM pg_stat_activity
                WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%FROM "users_organizations"%ORDER BY%FOR NO KEY UPDATE%'`);
            return Number(waiting) === 1;
        });
        proxy.clear();
        assert.equal((await first).status, 200);
        assert.equal((await second).status, 200);
    } finally {
        proxy.clear();
        await Promise.allSettled([first, second]);
    }
    const state = await profile();
    assert.equal(state.organizations.length, 0);
    assert.equal(state.twoFactorEnabled, false);
    assert.deepEqual(await sql(db, `SELECT COUNT(*) FROM devices WHERE user_uuid = '${state.id}' AND twofactor_remember IS NOT NULL`), ["0"]);
    for (const scope of ["org_uuid IS NULL", `org_uuid = '${organization.id}'`]) {
        assert.deepEqual(await sql(db, `SELECT COUNT(*) FROM event WHERE user_uuid = '${state.id}' AND event_type = 1003 AND ${scope}`), ["2"]);
    }
});
