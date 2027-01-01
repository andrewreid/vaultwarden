// NET-01: ingress and client-visible behavior on a standalone process.
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { EXTERNAL_URL, Recorder, Server, encrypted, matchesExpected, normalize, signUp, until, upgradeStatus } from "./lib.mjs";

const options = { skip: EXTERNAL_URL && "needs a local server with controlled configuration" };

test("NET-01 forwarded addresses and device approval", options, async (t) => {
    const server = await Server.start({ IP_HEADER: "X-Forwarded-For", IP_HEADER_TRUSTED_PROXIES: "127.0.0.1,10.0.0.0/8" });
    try {
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        const requester = recorder.device(alice.account, "requester");
        await requester.login();
        recorder.calls = [];
        const headers = { "X-Forwarded-For": "198.51.100.3, 203.0.113.8, 10.0.0.2" };
        const created = await recorder.call("requester", "POST", "/api/auth-requests", { headers, json: {
            email: alice.account.email, deviceIdentifier: requester.id, publicKey: "a2V5", accessCode: "synthetic code", type: 0,
        } });
        assert.equal(created.status, 200);
        assert.equal(created.body.requestIpAddress, "203.0.113.8");
        await alice.ok("PUT", `/api/auth-requests/${created.body.id}`, {
            deviceIdentifier: alice.id, key: encrypted("key"), masterPasswordHash: null, requestApproved: true,
        });
        const path = `/api/auth-requests/${created.body.id}/response?code=synthetic%20code`;
        const different = await recorder.call("different address", "GET", path, { headers: { "X-Forwarded-For": "203.0.113.9" } });
        const same = await recorder.call("same address", "GET", path, { headers });
        assert.notEqual(different.status, 200);
        assert.equal(same.status, 200);
        const form = { grant_type: "password", username: alice.account.email, password: "synthetic code", scope: "api offline_access", client_id: "web", deviceType: "9", deviceIdentifier: requester.id, deviceName: requester.name, authRequest: created.body.id };
        const wrongGrant = await recorder.call("wrong grant IP", "POST", "/identity/connect/token", { form, headers: { "X-Forwarded-For": "203.0.113.9" } });
        assert.equal(wrongGrant.status, 400, "a different address cannot redeem the approved request");
        const rightGrant = await recorder.call("matching grant IP", "POST", "/identity/connect/token", { form, headers });
        assert.equal(rightGrant.status, 200);
        matchesExpected(t, "net01.address-and-approval", normalize(recorder.calls, recorder));
    } finally { await server.stop(); }
});

test("NET-01 header trust and path prefix", options, async (t) => {
    const server = await Server.start();
    const vault = mkdtempSync(join(tmpdir(), "net01-web-"));
    writeFileSync(join(vault, "index.html"), "fixture");
    try {
        const results = {};
        const alice = await signUp(new Recorder(server), "prefix");
        for (const [name, env, headers] of [
            ["unconfigured header", {}, { "X-Forwarded-For": "203.0.113.8" }],
            ["configured header", { IP_HEADER: "X-Forwarded-For" }, { "X-Forwarded-For": "203.0.113.8" }],
            ["duplicate headers", { IP_HEADER: "X-Forwarded-For", IP_HEADER_TRUSTED_PROXIES: "127.0.0.1,10.0.0.0/8" }, { "X-Forwarded-For": ["198.51.100.3", "203.0.113.8, 10.0.0.2"] }],
            ["malformed rightmost", { IP_HEADER: "X-Forwarded-For" }, { "X-Forwarded-For": "203.0.113.8, invalid" }],
            ["header disabled", { IP_HEADER: "none" }, { "X-Real-IP": "203.0.113.8" }],
            ["untrusted peer", { IP_HEADER: "X-Real-IP", IP_HEADER_TRUSTED_PROXIES: "192.0.2.1" }, { "X-Real-IP": "203.0.113.8" }],
        ]) {
            await server.restart(env);
            // The anonymous hub logs the selected client address when handling the upgrade.
            const before = server.log.length;
            assert.equal(await upgradeStatus(`${server.url}/notifications/anonymous-hub?token=x`, headers), 101);
            const match = await until("the address is logged", () => server.log.slice(before).match(/Accepting Anonymous Rocket WS connection from (\S+)\r?\n/));
            results[name] = match[1];
        }
        await server.restart({ DOMAIN: `${server.url}/vault`, WEB_VAULT_ENABLED: "true", WEB_VAULT_FOLDER: vault });
        for (const path of ["/vault/index.html", "/index.html", "/vault/api/config"]) {
            const response = await fetch(server.url + path, { redirect: "manual", signal: AbortSignal.timeout(5000) });
            results[path] = { status: response.status, location: response.headers.get("location") };
            await response.arrayBuffer();
        }
        results["prefixed hub"] = await upgradeStatus(`${server.url}/vault/notifications/hub?access_token=${alice.token}`);
        results["prefixed anonymous hub"] = await upgradeStatus(`${server.url}/vault/notifications/anonymous-hub?Token=x`);
        matchesExpected(t, "net01.headers-prefix", results);
    } finally { await server.stop(); rmSync(vault, { recursive: true, force: true }); }
});

test("NET-01 oversize attachment reservation", options, async (t) => {
    const server = await Server.start();
    try {
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        const cipher = await alice.ok("POST", "/api/ciphers", { type: 1, name: encrypted("name"), notes: null, favorite: false, login: { username: encrypted("user"), password: encrypted("password"), uris: null, totp: null } });
        recorder.calls = [];
        await alice.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, { key: encrypted("key"), fileName: encrypted("name"), fileSize: 550502400 });
        recorder.calls = [];
        const response = await alice.call("POST", `/api/ciphers/${cipher.id}/attachment/v2`, { key: encrypted("key"), fileName: encrypted("name"), fileSize: 550502401 });
        assert.equal(response.status, 400);
        matchesExpected(t, "net01.oversize-reservation", normalize(recorder.calls, recorder));
    } finally { await server.stop(); }
});

test("NET-01 hub upgrade and anonymous limit", options, async (t) => {
    const server = await Server.start({ IP_HEADER_TRUSTED_PROXIES: "127.0.0.1" });
    const sockets = [];
    try {
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        const base = `${server.url}/notifications`;
        // The status-only probes may still be closing while the loopback address fills its slots.
        const probeHeaders = { "X-Real-IP": "203.0.113.8" };
        const results = {
            authenticated: await upgradeStatus(`${base}/hub?access_token=${alice.token}`),
            missing: await upgradeStatus(`${base}/hub`),
            invalid: await upgradeStatus(`${base}/hub?access_token=invalid`),
            anonymous: await upgradeStatus(`${base}/anonymous-hub?token=test`, probeHeaders),
            anonymousCapitalized: await upgradeStatus(`${base}/anonymous-hub?Token=test`, probeHeaders),
            anonymousMissing: await upgradeStatus(`${base}/anonymous-hub`),
        };
        assert.equal(results.anonymousCapitalized, 101, "the Bitwarden client's Token parameter upgrades");
        for (let i = 0; i < 25; i++) {
            const socket = new WebSocket(`${base.replace(/^http/, "ws")}/anonymous-hub?token=${i}`);
            sockets.push(socket);
            await Promise.race([
                new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; }),
                new Promise((_, reject) => setTimeout(() => reject(new Error("socket timeout")), 5000).unref()),
            ]);
        }
        results.limit = await upgradeStatus(`${base}/anonymous-hub?token=overflow`);
        matchesExpected(t, "net01.hubs", results);
    } finally {
        for (const socket of sockets) socket.close();
        await server.stop();
    }
});


test("NET-01 both hubs echo SignalR keep-alives", options, async (t) => {
    const server = await Server.start();
    try {
        const alice = await signUp(new Recorder(server), "echo");
        for (const path of [`/notifications/hub?access_token=${alice.token}`, "/notifications/anonymous-hub?Token=x"]) {
            const socket = new WebSocket(server.url.replace(/^http/, "ws") + path);
            t.after(() => socket.close());
            socket.binaryType = "arraybuffer";
            const messages = [];
            socket.onmessage = ({ data }) => messages.push(Buffer.from(data));
            await Promise.race([new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; }), new Promise((_, reject) => setTimeout(() => reject(new Error("open timeout")), 5000).unref())]);
            socket.send('{"protocol":"messagepack","version":1}\x1e');
            await until("handshake", () => messages.shift());
            const ping = Buffer.from([2, 0x91, 6]);
            socket.send(ping);
            const echoed = await until("keep-alive echo", () => messages.shift());
            assert.deepEqual(echoed, ping);
            socket.close();
        }
    } finally { await server.stop(); }
});
