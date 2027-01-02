// Logins that start on one replica and finish on the other, and what the other replica makes of what was used already.
// See docs/ha/IAM-03-authentication-state-store.md.
//
// In each race, both replicas get a request with the same code while a lock keeps them from writing to the table that the
// code is in. Both have then found it unused when the lock goes, so the order of the writes alone decides.

import assert from "node:assert/strict";
import { rmSync } from "node:fs";
import { test } from "node:test";

import { Authenticator, Mailbox, claims, totpCodes } from "../standalone-baseline/authenticators.mjs";
import { PASSWORD_HASH, Recorder, encrypted, signUp, until } from "../standalone-baseline/lib.mjs";
import { clientId, provider, signIn } from "../standalone-baseline/oidc-provider.mjs";
import { Lab } from "./lab.mjs";

const DOMAIN = "http://localhost";
const PROVIDER = { authenticator: 0, email: 1, remember: 5, webauthn: 7 };
const ACCESS_CODE = "synthetic code";
const secret = { masterPasswordHash: PASSWORD_HASH };

const second = (type, code, extra) => ({ twoFactorProvider: type, twoFactorToken: code, ...extra });

// The same device with the same tokens, on another replica
const on = (recorder, device) =>
    Object.assign(recorder.device(device.account, device.name), { id: device.id, token: device.token });

const login = (device, extra = {}) =>
    device.tokenRequest({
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

function accepted({ status, body }) {
    assert.equal(status, 200, JSON.stringify(body));
    return body;
}

function refused({ status, body }, message) {
    assert.equal(status, 400, JSON.stringify(body));
    assert.match(body.message, message);
    assert.equal(body.access_token, undefined);
}

const asked = ({ status, body }, type) => {
    assert.equal(status, 400, JSON.stringify(body));
    assert.ok(Object.hasOwn(body.TwoFactorProviders2, type), JSON.stringify(body));
    return body.TwoFactorProviders2[type];
};

async function enableTotp(device) {
    const { authenticator: { key }, userVerificationToken } = await device.ok("POST", "/api/two-factor/get-authenticator", secret);
    const [first, ...codes] = await totpCodes(key);
    await device.ok("PUT", "/api/two-factor/authenticator", { key, token: first, userVerificationToken });
    return codes;
}

async function enableEmail(device, mailbox) {
    const { email } = device.account;
    const { userVerificationToken } = await device.ok("POST", "/api/two-factor/get-email", secret);
    await device.ok("POST", "/api/two-factor/send-email", { email, userVerificationToken });
    await device.ok("PUT", "/api/two-factor/email", { email, token: await mailbox.code(email), userVerificationToken });
}

// Registers the key on the other replica than the one that made the challenge
async function enableWebauthn(device, there) {
    const { userVerificationToken } = await device.ok("POST", "/api/two-factor/get-webauthn", secret);
    const { options } = await device.ok("POST", "/api/two-factor/get-webauthn-challenge", { userVerificationToken });
    const authenticator = new Authenticator(DOMAIN);
    const answer = { id: 1, name: "synthetic key", deviceResponse: authenticator.register(options), userVerificationToken };
    await there.ok("PUT", "/api/two-factor/webauthn", answer);
    refused(await device.call("PUT", "/api/two-factor/webauthn", answer), /^Invalid verification token/);
    return authenticator;
}

const ask = async (device) => (await device.ok("POST", "/api/auth-requests", {
    email: device.account.email,
    deviceIdentifier: device.id,
    publicKey: "a2V5",
    accessCode: ACCESS_CODE,
    type: 0,
}, { token: undefined })).id;

const answerRequest = (device, id, requestApproved) =>
    device.call("PUT", `/api/auth-requests/${id}`, {
        deviceIdentifier: device.id,
        key: encrypted("user key for the requesting device"),
        masterPasswordHash: null,
        requestApproved,
    });

test("authentication across two replicas", { timeout: 240_000 }, async (t) => {
    const lab = new Lab();
    let cleanedUp = false;
    process.once("exit", (code) => {
        if (code !== 0 || !cleanedUp) process.stderr.write(`Fault evidence retained at ${lab.evidence}\n`);
        else if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    });
    let interrupted = false;
    for (const [signal, code] of [["SIGTERM", 143], ["SIGINT", 130]]) {
        const interrupt = () => {
            if (interrupted) return;
            interrupted = true;
            void lab.close().then(() => process.exit(code), () => process.exit(1));
        };
        process.on(signal, interrupt);
        t.after(() => process.off(signal, interrupt));
    }
    t.after(async () => {
        await lab.close();
        cleanedUp = true;
    });
    await lab.start();
    if (interrupted) return;

    const mailbox = await Mailbox.open();
    t.after(() => mailbox.close());
    const idp = await provider(t);
    const env = {
        // Both are behind one name, which WebAuthn and the identity provider need
        DOMAIN,
        ...mailbox.env,
        PUSH_ENABLED: "false",
        SSO_ENABLED: "true",
        SSO_SIGNUPS_MATCH_EMAIL: "true",
        SSO_AUTHORITY: idp.issuer,
        SSO_CLIENT_ID: clientId,
        SSO_CLIENT_SECRET: "synthetic-client-secret",
    };
    await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "restart", env)));
    const [a, b] = ["A", "B"].map((replica) => new Recorder(lab.server(replica)));
    b.suffix = a.suffix;

    // A new account, logged in on A, with a second device that isn't yet
    const account = async (name) => {
        const first = await signUp(a, name);
        const laptop = a.device(first.account, "laptop");
        return { first, firstOnB: on(b, first), laptop, laptopOnB: on(b, laptop) };
    };

    // Lets both write at the same time, and returns both answers
    async function race(table, ...requests) {
        const waiting = async (kind) => Number(await lab.db.sql(`SELECT count(DISTINCT application_name) FROM pg_stat_activity
            WHERE ${kind} AND datname = current_database()`));
        const lock = lab.db.sql(`BEGIN; LOCK TABLE ${table} IN EXCLUSIVE MODE; SELECT pg_sleep(12)`, { application: "holder", timeout: 20_000 })
            .catch(() => {});
        try {
            await until(`${table} is locked`, () => waiting("application_name = 'holder' AND wait_event = 'PgSleep'"));
            const answers = requests.map((request) => request());
            await until("both replicas wait to write", async () =>
                await waiting("application_name IN ('vw-A', 'vw-B') AND wait_event_type = 'Lock'") === 2, 8_000);
            await lab.db.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'holder'");
            return await Promise.all(answers);
        } finally {
            await lock;
        }
    }

    function oneWins(answers, message) {
        assert.deepEqual(answers.map(({ status }) => status).sort(), [200, 400], "exactly one replica accepts it");
        refused(answers.find(({ status }) => status === 400), message);
    }

    await t.test("an SSO login", async () => {
        const { first, firstOnB } = await account("sso");
        idp.setEmail(first.account.email);
        const submit = await signIn(lab.server("A"), idp, first, { callbackServer: lab.server("B") });
        accepted(await submit({}, first));
        refused(await submit({}, firstOnB), /^Invalid code cannot retrieve sso auth$/);
        refused(await submit({}, first), /^Invalid code cannot retrieve sso auth$/);
    });

    await t.test("an SSO login with a second factor", async () => {
        const { first, firstOnB } = await account("sso-totp");
        const [code] = await enableTotp(first);
        idp.setEmail(first.account.email);
        // The provider has one identity, which the last login linked to another account
        await lab.db.sql("DELETE FROM sso_users");
        const submit = await signIn(lab.server("A"), idp, first, { callbackServer: lab.server("B") });
        asked(await submit({}, first), PROVIDER.authenticator);
        const exchanges = idp.calls.length;
        refused(await submit(second(PROVIDER.authenticator, "0000000"), firstOnB), /^Invalid TOTP code!/);
        accepted(await submit(second(PROVIDER.authenticator, code), firstOnB));
        assert.equal(idp.calls.length, exchanges, "the identity is the one that the other replica stored");
        refused(await submit({}, first), /^Invalid code cannot retrieve sso auth$/);
    });

    await t.test("a login with a passkey", async () => {
        const { first, firstOnB, laptop, laptopOnB } = await account("passkey");
        const authenticator = new Authenticator(DOMAIN);
        const { options, token } = await first.ok("POST", "/api/webauthn/attestation-options", secret);
        const created = { deviceResponse: authenticator.register(options), name: "synthetic", token, supportsPrf: false };
        await firstOnB.ok("POST", "/api/webauthn", created);

        const { body: challenge } = await a.call("anyone", "GET", "/identity/accounts/webauthn/assertion-options");
        const answer = JSON.stringify(authenticator.sign(challenge.options));
        const use = (device) => device.tokenRequest({
            grant_type: "webauthn",
            token: challenge.token,
            deviceResponse: answer,
            scope: "api offline_access",
            client_id: "web",
            deviceType: "9",
            deviceIdentifier: device.id,
            deviceName: device.name,
        });
        accepted(await use(laptopOnB));
        for (const device of [laptop, laptopOnB]) assert.equal((await use(device)).status, 400);
    });

    await t.test("codes by email", async () => {
        const { first, laptop, laptopOnB } = await account("email");
        await enableEmail(first, mailbox);
        const { email } = first.account;
        const send = async () => {
            await laptop.ok("POST", "/api/two-factor/send-email-login", { email, deviceIdentifier: laptop.id, ...secret });
            return mailbox.code(email);
        };
        asked(await login(laptop), PROVIDER.email);
        const code = await send();
        const wrong = code === "000000" ? "000001" : "000000";
        refused(await login(laptopOnB, second(PROVIDER.email, wrong)), /^Token is invalid!/);
        accepted(await login(laptopOnB, second(PROVIDER.email, code)));
        for (const device of [laptop, laptopOnB]) refused(await login(device, second(PROVIDER.email, code)), /^No token available!/);

        // The attempts on both count together
        const guessed = await send();
        for (const device of [laptop, laptopOnB, laptop]) {
            refused(await login(device, second(PROVIDER.email, guessed === wrong ? "000002" : wrong)), /^Token is invalid!/);
        }
        refused(await login(laptopOnB, second(PROVIDER.email, guessed)), /^No token available!/);

        const raced = second(PROVIDER.email, await send());
        oneWins(await race("twofactor", () => login(laptop, raced), () => login(laptopOnB, raced)), /^No token available!/);
    });

    await t.test("a login that another device approves", async () => {
        const { first, firstOnB, laptop, laptopOnB } = await account("approval");
        accepted(await login(laptop));
        const id = await ask(laptop);
        const withRequest = { password: ACCESS_CODE, authRequest: id };
        refused(await login(laptopOnB, withRequest), /^Username or access code is incorrect/);
        accepted(await answerRequest(firstOnB, id, true));
        refused(await answerRequest(first, id, false), /already exists$/);
        const { requestApproved } = accepted(await laptop.call("GET", `/api/auth-requests/${id}/response?code=${encodeURIComponent(ACCESS_CODE)}`));
        assert.equal(requestApproved, true);
        accepted(await login(laptopOnB, withRequest));
        for (const device of [laptop, laptopOnB]) refused(await login(device, withRequest), /^Username or access code is incorrect/);

        const shared = await ask(laptop);
        accepted(await answerRequest(first, shared, true));
        const both = { password: ACCESS_CODE, authRequest: shared };
        oneWins(await race("auth_requests", () => login(laptop, both), () => login(laptopOnB, both)), /^Username or access code is incorrect/);

        const raced = await ask(laptop);
        oneWins(await race("auth_requests", () => answerRequest(first, raced, true), () => answerRequest(firstOnB, raced, false)), /already exists$/);
    });

    await t.test("TOTP codes and remembered devices", async () => {
        const { first, laptop, laptopOnB } = await account("totp");
        const [code, next] = await enableTotp(first);
        const withCode = second(PROVIDER.authenticator, code, { twoFactorRemember: 1 });
        const { TwoFactorToken: replaced } = accepted(await login(laptop, withCode));
        for (const device of [laptopOnB, laptop]) refused(await login(device, withCode), /^Invalid TOTP code!/);
        accepted(await login(laptopOnB, second(PROVIDER.remember, replaced)));

        // Two tokens of the same second are the same
        const issued = claims(replaced).nbf;
        await until("the next second", () => Date.now() / 1000 >= issued + 1);
        // Leaves the record of a pending second factor, which two logins at the same time can't both create
        asked(await login(laptop), PROVIDER.authenticator);
        const raced = second(PROVIDER.authenticator, next, { twoFactorRemember: 1 });
        const answers = await race("twofactor", () => login(laptop, raced), () => login(laptopOnB, raced));
        oneWins(answers, /^Invalid TOTP code!/);
        const { TwoFactorToken: latest } = answers.find(({ status }) => status === 200).body;
        accepted(await login(laptop, second(PROVIDER.remember, latest)));
        // One that was replaced is refused, and takes the other with it
        asked(await login(laptopOnB, second(PROVIDER.remember, replaced)), PROVIDER.authenticator);
        asked(await login(laptop, second(PROVIDER.remember, latest)), PROVIDER.authenticator);
    });

    await t.test("a security key as the second factor", async () => {
        const { first, firstOnB, laptop, laptopOnB } = await account("webauthn");
        const authenticator = await enableWebauthn(first, firstOnB);
        const sign = async () => second(PROVIDER.webauthn, JSON.stringify(authenticator.sign(asked(await login(laptop), PROVIDER.webauthn))));
        const answer = await sign();
        accepted(await login(laptopOnB, answer));
        for (const device of [laptop, laptopOnB]) refused(await login(device, answer), /^Can't recover login challenge$/);

        const raced = await sign();
        oneWins(await race("twofactor", () => login(laptop, raced), () => login(laptopOnB, raced)), /^Can't recover login challenge$/);
    });

    await t.test("codes for protected actions", async () => {
        const { first, firstOnB } = await account("otp");
        const request = async () => {
            await first.ok("POST", "/api/accounts/request-otp");
            return { OTP: await mailbox.code(first.account.email) };
        };
        const verify = (device, otp) => device.call("POST", "/api/accounts/verify-otp", otp);
        const otp = await request();
        accepted(await verify(firstOnB, otp));
        for (const device of [first, firstOnB]) refused(await verify(device, otp), /^Protected action token not found/);

        const raced = await request();
        oneWins(await race("twofactor", () => verify(first, raced), () => verify(firstOnB, raced)), /^Protected action token not found/);
    });

    await t.test("the same SSO authorization on both", async () => {
        const { first, firstOnB } = await account("sso-race");
        await enableTotp(first);
        idp.setEmail(first.account.email);
        await lab.db.sql("DELETE FROM sso_users");
        const submit = await signIn(lab.server("A"), idp, first, { callbackServer: lab.server("B") });
        // It has its identity once the second factor is asked for, which both then use
        asked(await submit({}, first), PROVIDER.authenticator);
        await lab.db.sql(`DELETE FROM twofactor USING users
            WHERE users.uuid = user_uuid AND email = '${first.account.email}'`);
        oneWins(await race("sso_auth", () => submit({}, first), () => submit({}, firstOnB)), /^Invalid code cannot retrieve sso auth$/);
    });
});
