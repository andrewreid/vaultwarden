// Characterize the three existing OIDC session modes without an external provider or web vault.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { Authenticator, claims, totpCodes } from "./authenticators.mjs";
import { applyClientResponse, expectUnavailable } from "./iam04-client.mjs";
import { sql, withLatin1Mysql } from "./database.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, encrypted, signUp, until } from "./lib.mjs";
import { clientId, provider, signIn, subject } from "./oidc-provider.mjs";

import { migrate, needsPostgres, startThroughProxy } from "./through-proxy.mjs";

const ownServer = { skip: Boolean(EXTERNAL_URL) };
async function start(t, providerOptions = {}, env = {}) {
    const idp = await provider(t, providerOptions);
    const server = await Server.start({
        SSO_ENABLED: "true",
        SSO_ONLY: "true",
        SSO_AUTHORITY: idp.issuer,
        SSO_CLIENT_ID: clientId,
        SSO_CLIENT_SECRET: "synthetic-client-secret",
        ...env,
    });
    t.after(() => server.stop());
    return { idp, server, recorder: new Recorder(server) };
}

const refresh = (device, refresh_token) =>
    device.tokenRequest({ grant_type: "refresh_token", client_id: "web", refresh_token });

for (const mode of ["native", "access-only", "provider-refresh"]) {
    test(`OIDC login and refresh with ${mode} sessions`, ownServer, async (t) => {
        const email = `${randomBytes(8).toString("hex")}@example.test`;
        const { server, idp, recorder } = await start(
            t,
            { email, hasRefreshToken: mode === "provider-refresh" },
            { SSO_AUTH_ONLY_NOT_SESSION: String(mode === "native") },
        );
        const device = recorder.device({ email }, "sso-device");

        const refused = await device.tokenRequest({ grant_type: "password" });
        assert.equal(refused.status, 400);
        assert.equal(refused.body.message, "SSO sign-in is required");

        const login = await (await signIn(server, idp, device))();
        assert.equal(login.status, 200, JSON.stringify(login.body));
        assert.equal(login.body.scope, "api offline_access");
        assert.ok(login.body.UserDecryptionOptions);
        const old = claims(login.body.refresh_token);
        assert.equal(old.sub, "sso");
        assert.deepEqual(old.token, {
            native: null,
            "access-only": { Access: "opaque-access" },
            "provider-refresh": { Refresh: "opaque-authorization_code" },
        }[mode]);
        const profile = await device.ok("GET", "/api/accounts/profile", undefined, { token: login.body.access_token });
        assert.equal(profile.email, email);
        assert.deepEqual(idp.calls, ["authorization_code", "userinfo"]);

        const response = await refresh(device, login.body.refresh_token);
        assert.equal(response.status, 200, JSON.stringify(response.body));
        assert.equal(claims(response.body.access_token).sub, profile.id);
        const renewed = claims(response.body.refresh_token);
        if (mode === "access-only") {
            assert.equal(renewed.exp, old.exp);
            assert.equal(claims(response.body.access_token).exp, old.exp);
        }
        assert.equal(renewed.sub, "sso");
        assert.deepEqual(renewed.token, mode === "provider-refresh" ? { Refresh: "opaque-refresh_token" } : old.token);
        assert.deepEqual(idp.calls.slice(2), { native: [], "access-only": ["userinfo"], "provider-refresh": ["refresh_token"] }[mode]);
    });
}

for (const [name, options, expectedCalls] of [
    ["access-only token nearing expiry", { accessLifetime: 200 }, []],
    ["opaque refreshed token without an expiry", { hasRefreshToken: true, omitRefreshExpiry: true }, ["refresh_token"]],
]) {
    test(`OIDC refresh rejects an ${name}`, ownServer, async (t) => {
        const email = `${randomBytes(8).toString("hex")}@example.test`;
        const { server, idp, recorder } = await start(t, { email, ...options });
        const device = recorder.device({ email }, "sso-device");
        const login = await (await signIn(server, idp, device))();
        assert.equal(login.status, 200, JSON.stringify(login.body));
        const response = await refresh(device, login.body.refresh_token);
        assert.equal(response.status, 400);
        assert.deepEqual(response.body, { error: "invalid_grant" });
        assert.deepEqual(idp.calls, ["authorization_code", "userinfo", ...expectedCalls]);
    });
}

test("OIDC consumes the code and associates a trusted device with its account", ownServer, async (t) => {
    const { server, idp, recorder } = await start(t, {}, {
        SSO_ONLY: "false", SSO_SIGNUPS_MATCH_EMAIL: "true", SSO_TRUSTED_DEVICE_ENCRYPTION: "true",
    });
    const alice = await signUp(recorder, "alice");
    idp.setEmail(alice.account.email);
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    const deviceKeys = {
        encryptedUserKey: encrypted("user key"),
        encryptedPublicKey: encrypted("public key"),
        encryptedPrivateKey: encrypted("private key"),
    };
    await alice.ok("PUT", `/api/devices/${alice.id}/keys`, deviceKeys);
    const submit = await signIn(server, idp, alice);
    const response = await submit();
    assert.equal(response.status, 200, JSON.stringify(response.body));
    assert.equal(claims(response.body.access_token).sub, id);
    assert.equal(response.body.UserDecryptionOptions.TrustedDeviceOption?.EncryptedUserKey, deviceKeys.encryptedUserKey);
    assert.deepEqual(await sql(server, `SELECT identifier FROM sso_users WHERE user_uuid = '${id}'`), [`${idp.issuer}/${subject}`]);
    const replayed = await submit();
    assert.equal(replayed.status, 400);
    assert.equal(replayed.body.message, "Invalid code cannot retrieve sso auth");

    const disabled = await recorder.call("admin", "POST", `/admin/users/${id}/disable`, { headers: { "Content-Type": "application/json" } });
    assert.equal(disabled.status, 200);
    const refused = await (await signIn(server, idp, alice))();
    assert.equal(refused.status, 400);
    assert.equal(refused.body.message, "This user has been disabled");
});

// An account with TOTP that SSO finds by its email address, and a code that it can log in with
async function startWithTotp(t, env = {}) {
    const { server, idp, recorder } = await start(t, {}, { SSO_ONLY: "false", SSO_SIGNUPS_MATCH_EMAIL: "true", ...env });
    const alice = await signUp(recorder, "alice");
    idp.setEmail(alice.account.email);
    const secret = { masterPasswordHash: PASSWORD_HASH };
    const { authenticator, userVerificationToken } = await alice.ok("POST", "/api/two-factor/get-authenticator", secret);
    const { key } = authenticator;
    const [first, code] = await totpCodes(key);
    await alice.ok("PUT", "/api/two-factor/authenticator", { key, token: first, userVerificationToken });
    return { server, idp, alice, code };
}

test("OIDC asks for the second factor of the account, and checks the client again", ownServer, async (t) => {
    const { server, idp, alice, code } = await startWithTotp(t);

    const submit = await signIn(server, idp, alice);
    const refused = async (extra, message) => {
        const { status, body } = await submit(extra);
        assert.equal(status, 400, JSON.stringify(body));
        assert.match(body.message, message);
        assert.equal(body.access_token, undefined);
    };
    const totp = (twoFactorToken) => ({ twoFactorProvider: 0, twoFactorToken });
    const asked = await submit();
    assert.equal(asked.status, 400);
    assert.deepEqual(asked.body.TwoFactorProviders, ["0"]);
    await refused({ ...totp(code), code_verifier: randomBytes(32).toString("base64url") }, /^PKCE client challenge failed$/);
    await refused(totp("0000000"), /^Invalid TOTP code!/);

    // Neither used up the authorization or the code, and the provider isn't asked again
    const login = await submit(totp(code));
    assert.equal(login.status, 200, JSON.stringify(login.body));
    assert.deepEqual(idp.calls, ["authorization_code", "userinfo"]);
    await refused(totp(code), /^Invalid code cannot retrieve sso auth$/);
});

test("OIDC refuses a callback once there is an identity, without naming the state", ownServer, async (t) => {
    // At the level of a server in production, as debug logs the redirect of each login
    const { server, idp, alice, code } = await startWithTotp(t, { LOG_LEVEL: "info" });
    const submit = await signIn(server, idp, alice);
    assert.deepEqual((await submit()).body.TwoFactorProviders, ["0"]);

    const late = await submit.callAgain();
    const body = await late.text();
    assert.equal(late.status, 400, body);
    for (const state of submit.states) assert.ok(!body.includes(state), "the response has the state");
    await until("the refusal is logged", () => server.log.includes("SSO authorization was already used"));
    for (const state of submit.states) assert.ok(!server.log.includes(state), "the log has the state");

    // The login goes on with the identity that it had
    const login = await submit({ twoFactorProvider: 0, twoFactorToken: code });
    assert.equal(login.status, 200, JSON.stringify(login.body));
    assert.deepEqual(idp.calls, ["authorization_code", "userinfo"]);
});

test("OIDC dependency errors preserve a provider-backed session and genuine rejection ends it", ownServer, async (t) => {
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const { server, idp, recorder } = await start(t, { email, hasRefreshToken: true });
    const device = recorder.device({ email }, "sso-device");
    const exchangeCode = await signIn(server, idp, device);
    idp.fault("authorization_code", "fail");
    expectUnavailable(await exchangeCode(), "authorization-code endpoint 502");

    idp.fault("authorization_code", "ok");
    idp.fault("userinfo", "fail");
    expectUnavailable(await exchangeCode(), "userinfo endpoint 502");

    // The provider may have spent the previous authorization code during the failed login.
    idp.fault("userinfo", "ok");
    const login = await (await signIn(server, idp, device))();
    assert.equal(login.status, 200);
    const state = { access: login.body.access_token, refresh: login.body.refresh_token, cache: ["cached vault item"] };
    const before = { ...state };
    idp.fault("refresh_token", "fail");
    expectUnavailable(await refresh(device, state.refresh), "provider refresh endpoint 502");
    idp.fault("refresh_token", "hang");
    const started = performance.now();
    const outage = await refresh(device, state.refresh);
    expectUnavailable(outage, "provider refresh deadline");
    assert.ok(performance.now() - started >= 9_000, "used the existing provider request deadline");
    applyClientResponse("javascript", state, "refresh", outage);
    assert.deepEqual(state, before);

    idp.fault("refresh_token", "ok");
    const resumed = await refresh(device, state.refresh);
    assert.equal(resumed.status, 200);
    applyClientResponse("javascript", state, "refresh", resumed);
    assert.notEqual(state.refresh, before.refresh, "provider refresh rotation reached the client");
    assert.deepEqual(state.cache, before.cache);

    idp.fault("refresh_token", "reject");
    const rejected = await refresh(device, state.refresh);
    assert.equal(rejected.status, 400);
    assert.deepEqual(rejected.body, { error: "invalid_grant" });
    applyClientResponse("javascript", state, "refresh", rejected);
    assert.deepEqual(state, { access: undefined, refresh: undefined, cache: undefined });
});

test("native password, passkey and API-key authentication and refresh are independent of OIDC", ownServer, async (t) => {
    const origin = "http://localhost";
    const { idp, recorder } = await start(t, {}, { SSO_ONLY: "false", DOMAIN: origin });
    const device = await signUp(recorder, "native");
    const profile = await device.ok("GET", "/api/accounts/profile");
    const proof = { masterPasswordHash: PASSWORD_HASH };
    const { apiKey } = await device.ok("POST", "/api/accounts/api-key", proof);
    const authenticator = new Authenticator(origin);
    const { options, token } = await device.ok("POST", "/api/webauthn/attestation-options", proof);
    await device.ok("POST", "/api/webauthn", {
        deviceResponse: authenticator.register(options), token, name: "synthetic passkey", supportsPrf: false,
    });
    idp.fault("authorization_code", "fail");
    idp.fault("refresh_token", "fail");
    idp.fault("userinfo", "fail");
    assert.equal((await device.login()).status, 200);
    assert.equal((await device.refresh()).status, 200);
    const key = { grant_type: "client_credentials", client_id: `user.${profile.id}`, scope: "api",
        client_secret: apiKey, deviceType: "9", deviceIdentifier: device.id, deviceName: device.name };
    assert.equal((await device.tokenRequest(key)).status, 200);
    const challenge = await device.ok("GET", "/identity/accounts/webauthn/assertion-options");
    const passkey = await device.tokenRequest({
        grant_type: "webauthn", token: challenge.token, deviceResponse: JSON.stringify(authenticator.sign(challenge.options)),
        client_id: "web", scope: "api offline_access", deviceType: "9", deviceIdentifier: device.id, deviceName: device.name,
    });
    assert.equal(passkey.status, 200);
    assert.equal((await refresh(device, passkey.body.refresh_token)).status, 200);
    assert.deepEqual(idp.calls, []);
});


test("OIDC SQL failures preserve the pending login and keep its provider proof", {
    skip: Boolean(EXTERNAL_URL || process.env.VW_BASELINE_DATABASE_URL),
}, async (t) => {
    const { DatabaseSync } = await import("node:sqlite");
    const folder = mkdtempSync(join(tmpdir(), "vw-iam04-oidc-"));
    const path = join(folder, "db.sqlite3");
    let started;
    try {
        const email = `${randomBytes(8).toString("hex")}@example.test`;
        started = await start(t, { email }, { DATABASE_URL: `sqlite://${path}` });
        const { server, idp, recorder } = started;
        const device = recorder.device({ email }, "sso-device");
        const redeem = await signIn(server, idp, device);
        const db = new DatabaseSync(path);
        db.exec("PRAGMA legacy_alter_table = ON; PRAGMA busy_timeout = 5000");
        const without = async (table) => {
            db.exec(`ALTER TABLE ${table} RENAME TO unavailable`);
            try {
                return await redeem();
            } finally {
                db.exec(`ALTER TABLE unavailable RENAME TO ${table}`);
            }
        };
        try {
            expectUnavailable(await without("sso_auth"), "SSO authorization state lookup");
            assert.deepEqual(idp.calls, []);
            expectUnavailable(await without("sso_users"), "SSO account association lookup");
            assert.deepEqual(idp.calls, ["authorization_code", "userinfo"]);
            assert.equal((await redeem()).status, 200);
            assert.deepEqual(idp.calls, ["authorization_code", "userinfo"]);
        } finally {
            db.close();
        }
    } finally {
        await started?.server.stop();
        rmSync(folder, { recursive: true, force: true });
    }
});

test("OIDC access-token-only refresh retains the session when userinfo is unavailable", ownServer, async (t) => {
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const { server, idp, recorder } = await start(t, { email });
    const device = recorder.device({ email }, "sso-device");
    const login = await (await signIn(server, idp, device))();
    assert.equal(login.status, 200);
    idp.fault("userinfo", "fail");
    expectUnavailable(await refresh(device, login.body.refresh_token), "refresh userinfo endpoint 502");
    idp.fault("userinfo", "ok");
    assert.equal((await refresh(device, login.body.refresh_token)).status, 200);
});

test("OIDC distinguishes provider rejections from an authorization callback outage", ownServer, async (t) => {
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const { server, idp, recorder } = await start(t, { email });
    const device = recorder.device({ email }, "oidc-rejection");
    for (const mode of ["reject-plain-400", "reject-plain-401"]) {
        idp.fault("authorization_code", mode);
        assert.equal((await (await signIn(server, idp, device))()).status, 400, mode);
    }
    idp.fault("authorization_code", undefined);
    idp.fault("userinfo", "forbidden");
    assert.equal((await (await signIn(server, idp, device))()).status, 400);
    expectUnavailable(await (await signIn(server, idp, device, { providerError: "server_error" }))(), "provider callback outage");
    idp.fault("userinfo", undefined);
    assert.equal((await (await signIn(server, idp, device))()).status, 200);
});

test("SSO requires independent identity, email and approving-device lookups", needsPostgres, async (t) => {
    await migrate();
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const idp = await provider(t, { email });
    const { proxy, recorder, stop } = await startThroughProxy({
        SSO_ENABLED: "true", SSO_ONLY: "false", SSO_AUTHORITY: idp.issuer, SSO_CLIENT_ID: clientId,
        SSO_CLIENT_SECRET: "synthetic-client-secret", SSO_TRUSTED_DEVICE_ENCRYPTION: "true", SSO_SIGNUPS_MATCH_EMAIL: "true",
    });
    t.after(stop);
    // The existing native account has a master password so the SSO response checks trusted-device eligibility.
    const account = await signUp(recorder, "trusted");
    idp.setEmail(account.account.email);
    const device = recorder.device(account.account, "oidc");
    const redeem = await signIn(recorder.server, idp, device);
    const queries = [
        ["provider identity", /^SELECT .* INNER JOIN "sso_users"/s],
        ["matching email", /^SELECT .* LEFT OUTER JOIN "sso_users"/s],
        ["approving device", /^SELECT .* FROM "devices" WHERE \(?"devices"\."user_uuid" =/s],
    ];
    for (const [label, query] of queries) {
        const fault = proxy.interrupt("fail", query);
        try {
            expectUnavailable(await redeem(), label);
        } finally {
            proxy.clear();
        }
        assert.ok(fault.fired, label);
    }
    const recovered = await (await signIn(recorder.server, idp, device))();
    assert.equal(recovered.status, 200);
    const sync = () => device.call("GET", "/api/sync", undefined, { token: recovered.body.access_token });
    const fault = proxy.interrupt("fail", /^SELECT .* FROM "sso_users" WHERE/s);
    try {
        expectUnavailable(await sync(), "SSO link in sync");
    } finally {
        proxy.clear();
    }
    assert.ok(fault.fired);
    assert.equal((await sync()).status, 200);
});

test("first SSO login reports an unrepresentable latin1 name as permanent", {
    skip: Boolean(EXTERNAL_URL) || !process.env.VW_BASELINE_DATABASE_URL?.startsWith("mysql:"),
}, async (t) => withLatin1Mysql(async (url) => {
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const { server, idp, recorder } = await start(t, { email, name: "Ключ" }, { DATABASE_URL: url });
    try {
        const device = recorder.device({ email }, "latin1");
        for (const name of ["Ключ", "key🔑"]) {
            idp.setName(name);
            const answer = await (await signIn(server, idp, device))();
            assert.equal(answer.status, 500);
            assert.equal(answer.headers["retry-after"], undefined);
        }
        idp.setName("latin1");
        assert.equal((await (await signIn(server, idp, device))()).status, 200);
    } finally {
        await server.stop();
    }
}));
