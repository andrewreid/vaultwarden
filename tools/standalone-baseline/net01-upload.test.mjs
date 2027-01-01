// Large fixture: sends 526 MB without retaining the whole payload in memory.
// Run explicitly with VW_NET01_LARGE_UPLOAD=1. It needs temporary disk space for the upload.
import assert from "node:assert/strict";
import { test } from "node:test";
import { EXTERNAL_URL, Recorder, Server, encrypted, matchesExpected, signUp } from "./lib.mjs";

test("NET-01 oversized multipart attachment", { skip: EXTERNAL_URL || process.env.VW_NET01_LARGE_UPLOAD !== "1" }, async (t) => {
    const server = await Server.start();
    try {
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        const cipher = await alice.ok("POST", "/api/ciphers", { type: 1, name: encrypted("name"), notes: null, favorite: false, login: { username: encrypted("user"), password: encrypted("password"), uris: null, totp: null } });
        const size = 526_000_000;
        const reservation = await alice.ok("POST", `/api/ciphers/${cipher.id}/attachment/v2`, { key: encrypted("key"), fileName: encrypted("name"), fileSize: size });
        const prefix = Buffer.from('--net01boundary\r\nContent-Disposition: form-data; name="data"; filename="large"\r\nContent-Type: application/octet-stream\r\n\r\n');
        const suffix = Buffer.from("\r\n--net01boundary--\r\n");
        async function* body() {
            yield prefix;
            const chunk = Buffer.alloc(1024 * 1024);
            for (let left = size; left > 0; left -= chunk.length) yield chunk.subarray(0, Math.min(left, chunk.length));
            yield suffix;
        }
        const response = await fetch(`${server.url}/api${reservation.url}`, {
            method: "POST", headers: { Authorization: `Bearer ${alice.token}`, "Content-Type": "multipart/form-data; boundary=net01boundary", "Content-Length": String(prefix.length + size + suffix.length) },
            body: body(), duplex: "half", signal: AbortSignal.timeout(110_000),
        });
        const result = { status: response.status, contentType: response.headers.get("content-type"), body: await response.text() };
        assert.ok(result.status >= 400);
        matchesExpected(t, "net01.oversize-upload", result);
    } finally { await server.stop(); }
});
