// A loopback OIDC provider, which answers every exchange for the one identity that a test gives it, and a login with it.

import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { once } from "node:events";
import { createServer } from "node:http";

import { boundedFetch } from "./lib.mjs";

const idTokenLifetime = 3600;
export const clientId = "baseline";
export const subject = "baseline-user";
const base64json = (object) => Buffer.from(JSON.stringify(object)).toString("base64url");

export async function provider(t, { email, name, hasRefreshToken = false, accessLifetime = 3600, omitRefreshExpiry = false } = {}) {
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

// Signs in at the provider, and returns what redeems its code. `callbackServer` can be another process of the same server.
// With `providerError` the provider refuses, and the code redeems that. The result also has the `states` of the
// authorization, as the client and as the provider know it, and `callAgain` for another callback of the same browser.
export async function signIn(server, idp, device, { callbackServer = server, providerError } = {}) {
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
    callback.host = new URL(callbackServer.url).host;
    callback.searchParams.set(providerError ? "error" : "code", providerError ?? randomBytes(16).toString("hex"));
    callback.searchParams.set("state", authorization.searchParams.get("state"));
    const answer = () => boundedFetch(callback, { redirect: "manual", headers: { Cookie: binding.split(";")[0] } });
    const signedIn = await answer();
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
    const submit = (extra, on = device) => on.tokenRequest({ ...form, ...extra });
    return Object.assign(submit, {
        states: [state, callback.searchParams.get("state")],
        callAgain: () => {
            callback.searchParams.set("code", randomBytes(16).toString("hex"));
            return answer();
        },
    });
}
