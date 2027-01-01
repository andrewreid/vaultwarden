// Characterize the three existing OIDC session modes without an external provider or web vault.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { createServer } from "node:http";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { Authenticator, claims } from "./authenticators.mjs";
import { applyClientResponse, expectUnavailable } from "./iam04-client.mjs";
import { sql, withLatin1Mysql } from "./database.mjs";
import { boundedFetch, EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, signUp, encrypted } from "./lib.mjs";

import { migrate, needsPostgres, startThroughProxy } from "./through-proxy.mjs";

const idTokenLifetime = 3600;
const ownServer = { skip: Boolean(EXTERNAL_URL) };
const clientId = "baseline";
const subject = "baseline-user";
const base64json = (object) => Buffer.from(JSON.stringify(object)).toString("base64url");

async function provider(t, { email, name, hasRefreshToken = false, accessLifetime = 3600, omitRefreshExpiry = false } = {}) {
    const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    let issuer;
    let nonce;
    const calls = [];
    const faults = new Map();
    const inject = (endpoint, response) => {
        switch (faults.get(endpoint)) {
            case "hang": return true;
            case "fail":
                response.writeHead(502, { "Content-Type": "application/json" }).end('{"error":"invalid_grant"}');
                return true;
            case "reject":
                response.writeHead(401, { "Content-Type": "application/json" }).end('{"error":"invalid_grant"}');
                return true;
            case "reject-plain-400":
                response.writeHead(400, { "Content-Type": "text/plain" }).end("rejected");
                return true;
            case "reject-plain-401":
                response.writeHead(401, { "Content-Type": "text/plain" }).end("rejected");
                return true;
            case "forbidden":
                response.writeHead(403, { "Content-Type": "text/plain" }).end("forbidden");
                return true;
            default: return false;
        }
    };
    const http = createServer(async (request, response) => {
        let result;
        switch (request.url) {
            case "/.well-known/openid-configuration":
                result = {
                    issuer,
                    authorization_endpoint: `${issuer}/authorize`,
                    token_endpoint: `${issuer}/token`,
                    userinfo_endpoint: `${issuer}/userinfo`,
                    jwks_uri: `${issuer}/keys`,
                    response_types_supported: ["code"],
                    subject_types_supported: ["public"],
                    id_token_signing_alg_values_supported: ["RS256"],
                };
                break;
            case "/keys":
                result = { keys: [{ ...publicKey.export({ format: "jwk" }), kid: "baseline", alg: "RS256", use: "sig" }] };
                break;
            case "/token": {
                let body = "";
                for await (const chunk of request) body += chunk;
                const form = new URLSearchParams(body);
                const grant = form.get("grant_type");
                calls.push(grant);
                if (inject(grant, response)) return;
                result = { token_type: "Bearer", access_token: "opaque-access" };
                if (grant !== "refresh_token" || !omitRefreshExpiry) result.expires_in = accessLifetime;
                if (hasRefreshToken) result.refresh_token = `opaque-${grant}`;
                if (grant === "authorization_code") {
                    const iat = Math.floor(Date.now() / 1000);
                    const payload = { iss: issuer, sub: subject, aud: clientId, nonce, iat, exp: iat + idTokenLifetime };
                    const content = `${base64json({ alg: "RS256", kid: "baseline" })}.${base64json(payload)}`;
                    result.id_token = `${content}.${sign("sha256", Buffer.from(content), privateKey).toString("base64url")}`;
                }
                break;
            }
            case "/userinfo":
                calls.push("userinfo");
                if (inject("userinfo", response)) return;
                result = { sub: subject, email, email_verified: true, preferred_username: name };
                break;
            default:
                response.writeHead(404).end();
                return;
        }
        response.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(result));
    });
    http.listen(0, "127.0.0.1");
    await once(http, "listening");
    t.after(() => new Promise((resolve) => http.close(resolve)));
    issuer = `http://127.0.0.1:${http.address().port}`;
    return {
        issuer, calls,
        setEmail: (value) => { email = value; },
        setName: (value) => { name = value; },
        setNonce: (value) => { nonce = value; },
        fault: (endpoint, mode) => faults.set(endpoint, mode),
    };
}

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

async function exchange(server, idp, device, providerError) {
    const verifier = randomBytes(32).toString("base64url");
    const state = randomBytes(32).toString("hex");
    const params = new URLSearchParams({
        client_id: "web",
        redirect_uri: `${server.url}/sso-connector.html`,
        state,
        code_challenge: createHash("sha256").update(verifier).digest("base64url"),
        code_challenge_method: "S256",
    });
    const authorized = await boundedFetch(`${server.url}/identity/connect/authorize?${params}`, { redirect: "manual" });
    assert.equal(authorized.status, 307);
    const authorization = new URL(authorized.headers.get("location"));
    assert.equal(authorization.origin, idp.issuer);
    idp.setNonce(authorization.searchParams.get("nonce"));
    const binding = authorized.headers.get("set-cookie");
    assert.match(binding, /^VW_SSO_BINDING=.+; HttpOnly; SameSite=Lax; Path=\/identity\/connect\/; Max-Age=600$/i);
    const callback = new URL(authorization.searchParams.get("redirect_uri"));
    callback.searchParams.set(providerError ? "error" : "code", providerError ?? randomBytes(16).toString("hex"));
    callback.searchParams.set("state", authorization.searchParams.get("state"));
    const signedIn = await boundedFetch(callback, { redirect: "manual", headers: { Cookie: binding.split(";")[0] } });
    assert.equal(signedIn.status, 307);
    assert.match(signedIn.headers.get("set-cookie"), /^VW_SSO_BINDING=;/);
    const connector = new URL(signedIn.headers.get("location"));
    assert.equal(connector.searchParams.get("state"), state);
    const form = {
        grant_type: "authorization_code",
        client_id: "web",
        code: connector.searchParams.get("code"),
        code_verifier: verifier,
        scope: "api offline_access",
        deviceIdentifier: device.id,
        deviceName: device.name,
        deviceType: "9",
    };
    return () => device.tokenRequest(form);
}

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

        const login = await (await exchange(server, idp, device))();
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
        const login = await (await exchange(server, idp, device))();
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
    const submit = await exchange(server, idp, alice);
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
    const refused = await (await exchange(server, idp, alice))();
    assert.equal(refused.status, 400);
    assert.equal(refused.body.message, "This user has been disabled");
});

test("OIDC dependency errors preserve a provider-backed session and genuine rejection ends it", ownServer, async (t) => {
    const email = `${randomBytes(8).toString("hex")}@example.test`;
    const { server, idp, recorder } = await start(t, { email, hasRefreshToken: true });
    const device = recorder.device({ email }, "sso-device");
    const exchangeCode = await exchange(server, idp, device);
    idp.fault("authorization_code", "fail");
    expectUnavailable(await exchangeCode(), "authorization-code endpoint 502");

    idp.fault("authorization_code", "ok");
    idp.fault("userinfo", "fail");
    expectUnavailable(await exchangeCode(), "userinfo endpoint 502");

    // The provider may have spent the previous authorization code during the failed login.
    idp.fault("userinfo", "ok");
    const login = await (await exchange(server, idp, device))();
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
        const redeem = await exchange(server, idp, device);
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
    const login = await (await exchange(server, idp, device))();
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
        assert.equal((await (await exchange(server, idp, device))()).status, 400, mode);
    }
    idp.fault("authorization_code", undefined);
    idp.fault("userinfo", "forbidden");
    assert.equal((await (await exchange(server, idp, device))()).status, 400);
    expectUnavailable(await (await exchange(server, idp, device, "server_error"))(), "provider callback outage");
    idp.fault("userinfo", undefined);
    assert.equal((await (await exchange(server, idp, device))()).status, 200);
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
    const redeem = await exchange(recorder.server, idp, device);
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
    const recovered = await (await exchange(recorder.server, idp, device))();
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
            const answer = await (await exchange(server, idp, device))();
            assert.equal(answer.status, 500);
            assert.equal(answer.headers["retry-after"], undefined);
        }
        idp.setName("latin1");
        assert.equal((await (await exchange(server, idp, device))()).status, 200);
    } finally {
        await server.stop();
    }
}));
