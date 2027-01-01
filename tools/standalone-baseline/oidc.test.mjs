// Characterize the three existing OIDC session modes without an external provider or web vault.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { test } from "node:test";

import { claims, totpCodes } from "./authenticators.mjs";
import { sql } from "./database.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, signUp, encrypted } from "./lib.mjs";
import { clientId, provider, signIn, subject } from "./oidc-provider.mjs";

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

test("OIDC asks for the second factor of the account, and checks the client again", ownServer, async (t) => {
    const { server, idp, recorder } = await start(t, {}, { SSO_ONLY: "false", SSO_SIGNUPS_MATCH_EMAIL: "true" });
    const alice = await signUp(recorder, "alice");
    idp.setEmail(alice.account.email);
    const secret = { masterPasswordHash: PASSWORD_HASH };
    const { authenticator, userVerificationToken } = await alice.ok("POST", "/api/two-factor/get-authenticator", secret);
    const { key } = authenticator;
    const [first, code] = await totpCodes(key);
    await alice.ok("PUT", "/api/two-factor/authenticator", { key, token: first, userVerificationToken });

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
