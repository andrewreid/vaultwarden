// Characterize the three existing OIDC session modes without an external provider or web vault.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { createServer } from "node:http";
import { test } from "node:test";

import { claims } from "./authenticators.mjs";
import { boundedFetch, EXTERNAL_URL, Recorder, Server } from "./lib.mjs";

const lifetime = 3600;
const clientId = "baseline";
const subject = "baseline-user";
const base64json = (object) => Buffer.from(JSON.stringify(object)).toString("base64url");

async function provider(t, email, hasRefreshToken) {
    const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    let issuer;
    let nonce;
    const calls = [];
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
                result = { token_type: "Bearer", access_token: "opaque-access", expires_in: lifetime };
                if (hasRefreshToken) result.refresh_token = `opaque-${grant}`;
                if (grant === "authorization_code") {
                    const iat = Math.floor(Date.now() / 1000);
                    const payload = { iss: issuer, sub: subject, aud: clientId, nonce, iat, exp: iat + lifetime };
                    const content = `${base64json({ alg: "RS256", kid: "baseline" })}.${base64json(payload)}`;
                    result.id_token = `${content}.${sign("sha256", Buffer.from(content), privateKey).toString("base64url")}`;
                }
                break;
            }
            case "/userinfo":
                calls.push("userinfo");
                result = { sub: subject, email, email_verified: true };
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
    return { issuer, calls, setNonce: (value) => { nonce = value; } };
}

for (const mode of ["native", "access-only", "provider-refresh"]) {
    test(`OIDC login and refresh with ${mode} sessions`, { skip: Boolean(EXTERNAL_URL) }, async (t) => {
        const email = `${randomBytes(8).toString("hex")}@example.test`;
        const idp = await provider(t, email, mode === "provider-refresh");
        const server = await Server.start({
            SSO_ENABLED: "true",
            SSO_ONLY: "true",
            SSO_AUTHORITY: idp.issuer,
            SSO_CLIENT_ID: clientId,
            SSO_CLIENT_SECRET: "synthetic-client-secret",
            SSO_AUTH_ONLY_NOT_SESSION: String(mode === "native"),
        });
        t.after(() => server.stop());
        const recorder = new Recorder(server);
        const device = recorder.device({ email }, "sso-device");

        const refused = await device.tokenRequest({ grant_type: "password" });
        assert.equal(refused.status, 400);
        assert.equal(refused.body.message, "SSO sign-in is required");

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
        callback.searchParams.set("code", randomBytes(16).toString("hex"));
        callback.searchParams.set("state", authorization.searchParams.get("state"));
        const signedIn = await boundedFetch(callback, { redirect: "manual", headers: { Cookie: binding.split(";")[0] } });
        assert.equal(signedIn.status, 307);
        assert.match(signedIn.headers.get("set-cookie"), /^VW_SSO_BINDING=;/);
        const connector = new URL(signedIn.headers.get("location"));
        assert.equal(connector.searchParams.get("state"), state);
        const login = await device.tokenRequest({
            grant_type: "authorization_code",
            client_id: "web",
            code: connector.searchParams.get("code"),
            code_verifier: verifier,
            scope: "api offline_access",
            deviceIdentifier: device.id,
            deviceName: device.name,
            deviceType: "9",
        });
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

        const refresh = await device.tokenRequest({ grant_type: "refresh_token", client_id: "web", refresh_token: login.body.refresh_token });
        assert.equal(refresh.status, 200, JSON.stringify(refresh.body));
        assert.equal(claims(refresh.body.access_token).sub, profile.id);
        const renewed = claims(refresh.body.refresh_token);
        assert.equal(renewed.sub, "sso");
        assert.deepEqual(renewed.token, mode === "provider-refresh" ? { Refresh: "opaque-refresh_token" } : old.token);
        assert.deepEqual(idp.calls.slice(2), { native: [], "access-only": ["userinfo"], "provider-refresh": ["refresh_token"] }[mode]);
    });
}
