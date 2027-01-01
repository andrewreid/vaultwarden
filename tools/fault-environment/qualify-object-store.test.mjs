// Negative controls for the qualification of a store: broken targets that it has to fail on, and what its cleanup may touch.
// Needs no database and no server. Run with `node --test tools/fault-environment/qualify-object-store.test.mjs`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createServer, request as httpRequest } from "node:http";
import { join } from "node:path";
import { test } from "node:test";
import { until } from "../standalone-baseline/lib.mjs";
import { blockingPolicies, qualify } from "./qualify-object-store.mjs";
import { s3Stub } from "./stubs.mjs";

const SCRIPT = join(import.meta.dirname, "qualify-object-store.mjs");
const UNRELATED = "somebody/elses-file";
const outcome = (results) => Object.fromEntries(results.map(({ name, result }) => [name, result]));

async function serve(t, handler) {
    const server = createServer(handler).listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => {
        server.close();
        server.closeAllConnections();
    });
    return `http://127.0.0.1:${server.address().port}`;
}

// A store with a file of somebody else in it
async function startStub(t) {
    const stub = await s3Stub();
    t.after(() => stub.close());
    stub.objects.set(UNRELATED, Buffer.from("keep me"));
    return stub;
}

// The stub behind a server that answers some requests by itself: `answer` returns the response, or nothing to pass it on.
async function broken(t, stub, answer) {
    const endpoint = await serve(t, (request, response) => {
        const [status, headers, body] = answer(request, new URL(request.url, "http://stub")) || [];
        if (status) return response.writeHead(status, headers).end(body);
        request.pipe(httpRequest({ host: "127.0.0.1", port: stub.port, method: request.method, path: request.url, headers: request.headers, setHost: false },
            (upstream) => upstream.pipe(response.writeHead(upstream.statusCode, { ...upstream.headers, ...headers }))));
    });
    return stub.folder("run").replace(encodeURIComponent(stub.endpoint), encodeURIComponent(endpoint));
}

const deletions = (stub) => stub.submissions.filter(({ method }) => method === "DELETE").map(({ key }) => key);
function assertOnlyUnrelatedLeft(stub) {
    assert.deepEqual([...stub.objects.keys()], [UNRELATED], "what the run created is gone, and nothing else");
    assert.equal(stub.uploads.size, 0, "no multipart upload is left");
    assert.ok(deletions(stub).every((key) => /^run\/fil-02-[\da-f-]{36}\//.test(key)), "each deletion is below the folder of the run");
}

test("a store that ignores the prefix of a listing fails, and loses nothing of others", async (t) => {
    const stub = await startStub(t);
    stub.uploads.set("their-upload", { key: UNRELATED, parts: new Map() });
    const folder = await broken(t, stub, (_, { searchParams: query }) => query.has("list-type") && [200, {},
        `<ListBucketResult>${[...stub.objects.keys()].map((key) => `<Contents><Key>${key}</Key></Contents>`).join("")}</ListBucketResult>`]);
    assert.deepEqual(outcome(await qualify(folder, { only: ["read-after-write", "multipart"] })), { "read-after-write": "FAIL", multipart: "pass", cleanup: "pass" });
    assert.ok(stub.uploads.delete("their-upload"), "the upload of somebody else is still there");
    assertOnlyUnrelatedLeft(stub);
});

test("files that can't be deleted fail the run", async (t) => {
    const stub = await startStub(t);
    stub.fault("keep");
    assert.deepEqual(outcome(await qualify(stub.folder("run"), { only: ["storage-class"] })), { "storage-class": "pass", cleanup: "FAIL" });
});

for (const state of ["Enabled", "Suspended"]) {
    test(`a bucket with versioning ${state} is refused before anything is written`, async (t) => {
        const stub = await startStub(t);
        stub.versioning = state;
        await assert.rejects(() => qualify(stub.folder("run")), new RegExp(`Refused: versioning of the bucket fixture-bucket is ${state}`));
        const folder = await broken(t, stub, (_, { searchParams: query }) => query.has("versioning") && [403, {}, "<Error><Code>AccessDenied</Code></Error>"]);
        await assert.rejects(() => qualify(folder), /Refused: can't tell whether the bucket/);
        assert.deepEqual(stub.submissions.map(({ operation }) => operation), ["VERSIONING"]);
    });
}

// `reached` resolves when the run is where the signal shall arrive, with what has to happen after the signal.
for (const [signal, code, reached] of [
    ["SIGTERM", 143, async (stub) => void await until("there are objects to clean up", () => stub.objects.size > 20)],
    ["SIGINT", 130, async (stub) => {
        const gate = stub.hold("PART", "run/");
        await gate.arrived();
        return gate.release;
    }],
    ["SIGTERM", 143, async (stub) => {
        const gate = stub.hold("INITIATE", "run/");
        await gate.arrived();
        return gate.release;
    }],
]) {
    test(`${signal} cleans up, ${reached.toString().match(/hold\("(\w+)/)?.[1] ?? "objects"} on the way`, { timeout: 60_000 }, async (t) => {
        const stub = await startStub(t);
        const arriving = reached(stub);
        const child = spawn(process.execPath, [SCRIPT], { env: { PATH: process.env.PATH, ATTACHMENTS_FOLDER: stub.folder("run") }, stdio: ["ignore", "pipe", "inherit"] });
        t.after(() => child.kill("SIGKILL"));
        const output = [];
        child.stdout.on("data", (chunk) => output.push(chunk));
        const closed = once(child, "close");
        const release = await arriving;
        child.kill(signal);
        if (release) {
            // The store finishes the request only after the signal. It has to be waited for, or what it creates stays.
            await new Promise((done) => setTimeout(done, 300));
            assert.equal(child.exitCode, null, "the run waits for the request");
            release();
        }
        const [exit] = await closed;
        const text = Buffer.concat(output).toString();
        assert.equal(exit, code, text);
        assert.match(text, /"name":"cleanup","result":"pass"[^]*Store: INTERRUPTED/);
        assertOnlyUnrelatedLeft(stub);
    });
}

test("a store without HEAD fails", async (t) => {
    const stub = await startStub(t);
    const folder = await broken(t, stub, ({ method }) => method === "HEAD" && [404]);
    const results = await qualify(folder, { only: ["read-after-write"] });
    assert.deepEqual(outcome(results), { "read-after-write": "FAIL", cleanup: "pass" });
    assert.match(results[0].observed, /HEAD after the write answered 404/);
    assertOnlyUnrelatedLeft(stub);
});

test("a cross-origin download has to return the file", async (t) => {
    const stub = await startStub(t);
    const domain = "https://vault.example";
    const cors = { "access-control-allow-origin": domain };
    for (const [name, answer, expected] of [
        ["allowed", [undefined, cors], "pass"],
        ["not allowed", [undefined, {}], "FAIL"],
        ["another origin", [undefined, { "access-control-allow-origin": "https://other.example" }], "FAIL"],
        ["refused", [403, cors, "cors"], "FAIL"],
        ["other bytes", [200, cors, "<html>"], "FAIL"],
        ["a redirect", [302, { ...cors, location: "/elsewhere" }], "FAIL"],
    ]) {
        const folder = await broken(t, stub, ({ headers, method }) => method === "GET" && headers.origin === domain && answer);
        assert.equal(outcome(await qualify(folder, { domain, only: ["bucket-cors"] }))["bucket-cors"], expected, name);
    }
    assertOnlyUnrelatedLeft(stub);
});

test("each enforcing policy of the web vault has to allow the store", async (t) => {
    const stub = await startStub(t);
    const allows = `default-src 'self'; connect-src 'self' ${stub.endpoint}`;
    for (const [name, status, headers, expected] of [
        ["one policy", 200, { "content-security-policy": allows }, "pass"],
        ["a second header that forbids", 200, { "content-security-policy": [allows, "connect-src 'none'"] }, "FAIL"],
        ["a second policy in one header", 200, { "content-security-policy": `${allows}, default-src 'self'` }, "FAIL"],
        ["a second policy about something else", 200, { "content-security-policy": [allows, "frame-ancestors 'none'"] }, "pass"],
        ["a second policy that is only reported", 200, { "content-security-policy": allows, "content-security-policy-report-only": "connect-src 'none'" }, "pass"],
        ["no policy", 200, {}, "FAIL"],
        ["no web vault", 404, { "content-security-policy": allows }, "FAIL"],
    ]) {
        const domain = await serve(t, (_, response) => response.writeHead(status, headers).end());
        assert.equal(outcome(await qualify(stub.folder("run"), { domain, only: ["web-vault-csp"] }))["web-vault-csp"], expected, name);
    }
});

test("sources of a policy are matched as a browser does", () => {
    const allowed = (source, target = "https://files.example/bucket/object") =>
        blockingPolicies(`connect-src ${source}`, target, "https://vault.example/").length === 0;
    for (const source of ["https://files.example", "https://files.example/", "https://files.example:443", "files.example", "*.example", "https:", "http:", "*",
        "http://files.example", "https://files.example:*", "https://files.example/bucket/", "HTTPS://FILES.EXAMPLE"]) assert.ok(allowed(source), source);
    for (const source of ["'none'", "", "'self'", "https://files.example.org", "https://example", "*.files.example", "https://files.example:8443",
        "wss://files.example", "data:", "https://files.example/other/", "https://files.example/bucket"]) assert.ok(!allowed(source), source);
    assert.ok(allowed("'self'", "https://vault.example/object"));
    assert.ok(!allowed("'none'; connect-src *"), "only the first directive of a name counts");
});
