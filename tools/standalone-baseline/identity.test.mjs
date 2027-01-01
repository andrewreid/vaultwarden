// How accounts log in, stay logged in, and get logged out. See docs/ha/IAM-01-authentication-state.md.
//
// The expectations list steps. A refusal is recorded with its complete answer, since clients decide from it whether to
// ask again or to log out. Of a success only what the fixture is about is recorded: api.test.mjs covers the rest.

import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { Authenticator, Mailbox, SigningKey, claims, totpCodes } from "./authenticators.mjs";
import {
    EXTERNAL_URL,
    Hub,
    PASSWORD_HASH,
    Recorder,
    Server,
    encrypted,
    matchesExpected,
    normalize,
    sharedServer,
    signUp,
    until,
    upgradeStatus,
} from "./lib.mjs";

const server = sharedServer();

const ownServer = { skip: EXTERNAL_URL && "needs to start the server itself" };
// These make SQL statements fail by changing the database behind the back of the server
const sqliteOnly = { skip: (EXTERNAL_URL || process.env.VW_BASELINE_DATABASE_URL) && "needs a SQLite database" };

const PROVIDER = { authenticator: 0, email: 1, remember: 5, webauthn: 7, recovery: 8 };
const MESSAGE = { folderCreate: 7, logOut: 11 };
const OTHER_PASSWORD_HASH = Buffer.from("another synthetic master password").toString("base64");
const ACCESS_CODE = "synthetic code";
const secret = { masterPasswordHash: PASSWORD_HASH };

// The steps of a fixture with their outcomes
class Steps {
    #steps = [];

    constructor(recorder) {
        this.recorder = recorder;
    }

    // Records the answer, where `success` is what to keep of the body if it is one
    add(step, { status, body }, success = () => undefined) {
        // The pages of Rocket, which it also has as JSON for a client that asks for that
        const refusal = `${body}`.startsWith("<!DOCTYPE html>") ? `<default page for ${status}>` : body;
        this.#steps.push({ step, status, body: status < 300 ? success(body) : refusal });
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
    return answer;
}

const second = (provider, code, extra) => ({ twoFactorProvider: provider, twoFactorToken: code, ...extra });
const remembered = ({ TwoFactorToken }) => ({ "remembers the device": Boolean(TwoFactorToken) });
const profile = (device) => device.call("GET", "/api/accounts/profile");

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
const approval = ({ requestApproved }) => ({ requestApproved });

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
    steps.add("the sessions from before", await alice.call("GET", "/api/two-factor", undefined, session), (body) => body);
    steps.matches(t, "recovery");
});

test("refresh tokens", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const original = alice.refreshToken;
    const answer = await alice.refresh();
    steps.add("refresh", answer, (body) => Object.keys(body).sort());
    const inner = (token) => claims(token).device_token;
    steps.note("the refresh replaced what the token refers to", inner(original) !== inner(alice.refreshToken));
    steps.add("the original token again", await alice.refresh(original), () => undefined);
    steps.add("without a token", await alice.tokenRequest({ grant_type: "refresh_token", client_id: "web" }));
    steps.add("a malformed token", await alice.refresh("malformed"));
    steps.add("an access token", await alice.refresh(alice.token));
    const forged = new SigningKey().reissue(alice.refreshToken, {});
    steps.add("a token with the signature of another key", await alice.refresh(forged));

    await login(alice);
    steps.note("another login replaced what the token refers to", inner(original) !== inner(alice.refreshToken));
    steps.add("the original token after another login", await alice.refresh(original), () => undefined);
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

// What the tokens and the open connection of each device are still good for after a change
async function changeWithTwoDevices(t, steps, change) {
    const { recorder } = steps;
    const alice = await signUp(recorder, "alice");
    const phone = recorder.device(alice.account, "phone");
    await phone.login();
    const hub = await phone.hub(t);
    const hubUrl = `${recorder.server.url}/notifications/hub?access_token=${phone.token}`;
    const password = await change(alice);

    for (const [name, device] of Object.entries({ "the acting device": alice, "the other device": phone })) {
        steps.add(`API on ${name}`, await profile(device));
        steps.add(`passkeys on ${name}`, await device.call("GET", "/api/webauthn"));
        steps.add(`refresh on ${name}`, await device.refresh());
    }
    if (password) {
        // An event that is caused last, by a device that logs in after the change
        const fresh = recorder.device(alice.account, "fresh");
        await login(fresh, { password });
        await fresh.ok("POST", "/api/folders", { name: encrypted("marker") });
        const messages = await hub.through((message) => message[4][0].Type === MESSAGE.folderCreate);
        steps.note("messages on the connection of the other device", messages.map((message) => message[4][0].Type));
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
        return PASSWORD_HASH;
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
        return OTHER_PASSWORD_HASH;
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
        return OTHER_PASSWORD_HASH;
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
        return PASSWORD_HASH;
    });
    steps.matches(t, "admin-deauthorization");
});

test("the personal API key", async (t) => {
    const recorder = new Recorder(await server());
    const steps = new Steps(recorder);
    const alice = await signUp(recorder, "alice");
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    const { apiKey } = await alice.ok("POST", "/api/accounts/api-key", secret);
    await enableTotp(alice);
    const cli = recorder.device(alice.account, "cli");
    const withKey = (client_id, client_secret) =>
        cli.tokenRequest({
            grant_type: "client_credentials",
            client_id,
            client_secret,
            scope: "api",
            deviceType: "8",
            deviceIdentifier: cli.id,
            deviceName: cli.name,
        });
    const session = ({ refresh_token }) => ({ "has a refresh token": Boolean(refresh_token) });
    steps.add("the key, with a second factor on the account", await withKey(`user.${id}`, apiKey), session);
    steps.add("a wrong key", await withKey(`user.${id}`, "wrong"));
    steps.add("an unknown account", await withKey(`user.${crypto.randomUUID()}`, apiKey));
    await alice.ok("POST", "/api/accounts/security-stamp", secret);
    steps.add("the key after all sessions were ended", await withKey(`user.${id}`, apiKey), session);
    steps.matches(t, "api-key");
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
    steps.add("login", await login(phone, withRequest(id)));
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

test("codes by email", ownServer, async (t) => {
    const mailbox = await Mailbox.open();
    try {
        await withServer(mailbox.env, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const { email } = alice.account;
            const { userVerificationToken } = await alice.ok("POST", "/api/two-factor/get-email", secret);
            await alice.ok("POST", "/api/two-factor/send-email", { email, userVerificationToken });
            const token = await mailbox.code(email);
            await alice.ok("PUT", "/api/two-factor/email", { email, token, userVerificationToken });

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
            const latest = await send();
            // They are random, so they can be the same
            if (replaced.code !== latest.code) await withCode(replaced.code);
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

const passkeyLogin = (device, token, deviceResponse) =>
    device.tokenRequest({
        grant_type: "webauthn",
        token,
        deviceResponse: JSON.stringify(deviceResponse),
        scope: "api offline_access",
        client_id: "web",
        deviceType: "9",
        deviceIdentifier: device.id,
        deviceName: device.name,
    });

async function createPasskey(device, origin) {
    const authenticator = new Authenticator(origin);
    const { options, token } = await device.ok("POST", "/api/webauthn/attestation-options", secret);
    const deviceResponse = authenticator.register(options);
    await device.ok("POST", "/api/webauthn", { deviceResponse, name: "synthetic", token, supportsPrf: false });
    return authenticator;
}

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
        steps.add("login, with a second factor on the account", await passkeyLogin(laptop, first.token, answer), remembered);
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
                    steps.note("messages about the approval to who asked", anonymous.pending);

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
                    await body((step, answer, success) => steps.add(`without ${table}: ${step}`, answer, success));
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
                // One of several settings, picked by a hash of the address
                add("prelogin", await prelogin());
                add("API", await profile(alice));
                add("refresh", await alice.refresh());
            });
            await without("devices", async (add) => {
                add("login", await login(alice));
                add("API", await profile(alice));
                add("refresh", await alice.refresh());
                add("is this device known", await knownDevice(), (known) => known);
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
                steps.add("without writes: refresh", await alice.refresh());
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
            steps.matches(t, "database-failures");
        });
    }),
);

// The server reads the device, and then writes all of it. Here, another process ends the sessions between the two.
test("a refresh while the sessions are ended", sqliteOnly, (t) =>
    withFolder(async (folder) => {
        const { DatabaseSync } = await import("node:sqlite");
        const path = join(folder, "db.sqlite3");
        const env = { DATABASE_URL: `sqlite://${path}`, DATABASE_CONN_INIT: "PRAGMA busy_timeout = 0;" };
        await withServer(env, async (own, recorder) => {
            const steps = new Steps(recorder);
            const alice = await signUp(recorder, "alice");
            const db = new DatabaseSync(path);
            db.exec("PRAGMA busy_timeout = 5000");

            const refreshMeanwhile = async () => {
                await login(alice);
                // The server can still read, and repeats its write until this transaction ends
                db.exec("BEGIN IMMEDIATE");
                const refreshed = alice.refresh();
                for (let i = 0; i < 3; i++) await recorder.call("anyone", "GET", "/api/config");
                db.prepare("DELETE FROM devices WHERE uuid = ?").run(alice.id);
                db.prepare("UPDATE users SET security_stamp = ?").run(crypto.randomUUID());
                db.exec("COMMIT");
                return refreshed;
            };
            // When the server only gets to read the device after the transaction, it refuses, and that proves nothing
            let refreshed = await refreshMeanwhile();
            for (let i = 0; i < 5 && refreshed.status !== 200; i++) refreshed = await refreshMeanwhile();
            steps.add("refresh", refreshed);
            steps.add("API with the new token", await profile(alice));
            steps.add("refresh again", await alice.refresh());
            db.close();
            steps.matches(t, "refresh-race");
        });
    }),
);
