// Loopback S3 fixture. Like the configuration tests, it checks the signing scope and uses synthetic credentials.
// Only the object operations used by these fixtures are implemented.
import assert from "node:assert/strict";
import { createServer } from "node:http";

import { until } from "./lib.mjs";

const BUCKET = "fixture-files";
const SCOPE = /fixture-key\/\d{8}\/us-west-2\/s3\/aws4_request/;
const XML = "application/xml";

async function requestBody(req) {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    return Buffer.concat(chunks);
}

export async function s3Fixture(t) {
    const objects = new Map();
    const uploads = new Map();
    const requests = [];
    const errors = [];
    let pause;
    let fault;

    const server = createServer(async (req, res) => {
        try {
            const url = new URL(req.url, "http://127.0.0.1");
            assert.match(req.headers.authorization ?? url.searchParams.get("X-Amz-Credential") ?? "", SCOPE);
            const list = url.searchParams.get("list-type") === "2";
            const path = decodeURIComponent(url.pathname).replace(/\/$/, "");
            assert.equal(path.split("/")[1], BUCKET);
            const key = list ? url.searchParams.get("prefix") : path.slice(BUCKET.length + 2);
            assert.match(key, /^(attachments|sends)\/[\da-f/-]+$/);
            const uploadId = url.searchParams.get("uploadId");
            let operation = list ? "LIST" : req.method;
            if (req.method === "POST" && url.searchParams.has("uploads")) operation = "INITIATE";
            else if (req.method === "PUT" && uploadId) operation = "PART";
            else if (req.method === "POST" && uploadId) operation = "COMPLETE";
            const ifNoneMatch = req.headers["if-none-match"] ?? null;
            const entry = { operation, key, ifNoneMatch };
            requests.push(entry);
            if (pause?.operation === operation && key.startsWith(pause.prefix)) {
                const gate = pause;
                pause = undefined;
                gate.entered = entry;
                await gate.release;
            }

            const finish = (status, body = "", contentType = XML) => {
                entry.status = status;
                res.writeHead(status, {
                    "Content-Length": Buffer.byteLength(body),
                    "Content-Type": contentType,
                    ETag: '"fixture-etag"',
                    "Last-Modified": "Mon, 01 Jan 2024 00:00:00 GMT",
                });
                res.end(req.method === "HEAD" ? undefined : body);
            };

            const body = ["PUT", "PART", "COMPLETE"].includes(operation) ? await requestBody(req) : undefined;
            if (operation === "PART") entry.size = body.length;
            if (fault?.operation === operation && key.startsWith(fault.prefix)) {
                const code = fault.status === 403 ? "AccessDenied" : "InternalError";
                finish(fault.status, `<Error><Code>${code}</Code><Message>Fixture failure</Message></Error>`);
                return;
            }
            if (["PUT", "COMPLETE"].includes(operation) && ifNoneMatch === "*" && objects.has(key)) {
                finish(412, "<Error><Code>PreconditionFailed</Code></Error>");
                return;
            }
            switch (operation) {
                case "PUT":
                    objects.set(key, body);
                    finish(200);
                    break;
                case "INITIATE": {
                    const id = String(requests.length);
                    uploads.set(id, { key, parts: new Map() });
                    finish(200, `<InitiateMultipartUploadResult><UploadId>${id}</UploadId></InitiateMultipartUploadResult>`);
                    break;
                }
                case "PART": {
                    const upload = uploads.get(uploadId);
                    assert.equal(upload?.key, key, "part belongs to the requested upload");
                    upload.parts.set(Number(url.searchParams.get("partNumber")), body);
                    finish(200);
                    break;
                }
                case "COMPLETE": {
                    const upload = uploads.get(uploadId);
                    assert.equal(upload?.key, key, "completion belongs to the requested upload");
                    const parts = Array.from(body.toString().matchAll(/<PartNumber>(\d+)<\/PartNumber>/g),
                        ([, number]) => Number(number));
                    assert.deepEqual(parts, [...upload.parts.keys()].sort((a, b) => a - b));
                    objects.set(key, Buffer.concat(parts.map((number) => upload.parts.get(number))));
                    uploads.delete(uploadId);
                    finish(200, `<CompleteMultipartUploadResult><ETag>"fixture-etag"</ETag></CompleteMultipartUploadResult>`);
                    break;
                }
                case "GET":
                case "HEAD":
                    if (objects.has(key)) finish(200, objects.get(key), "application/octet-stream");
                    else finish(404, "<Error><Code>NoSuchKey</Code></Error>");
                    break;
                case "DELETE":
                    objects.delete(key);
                    finish(204);
                    break;
                case "LIST": {
                    const contents = [...objects]
                        .filter(([name]) => name.startsWith(key))
                        .sort(([a], [b]) => a.localeCompare(b))
                        .map(([name, bytes]) => `<Contents><Key>${name}</Key><Size>${bytes.length}</Size>`
                            + "<LastModified>2024-01-01T00:00:00Z</LastModified></Contents>");
                    finish(200, `<ListBucketResult><IsTruncated>false</IsTruncated>${contents.join("")}</ListBucketResult>`);
                    break;
                }
                default:
                    assert.fail(`Unexpected S3 request: ${operation} ${key}`);
            }
        } catch (error) {
            errors.push(error);
            res.destroy();
        }
    });
    server.requestTimeout = 15_000;
    await new Promise((resolve, reject) => server.once("error", reject).listen(0, "127.0.0.1", resolve));
    t.after(async () => {
        server.closeAllConnections();
        await new Promise((resolve) => server.close(resolve));
        assert.deepEqual(errors, [], "the loopback S3 fixture accepted every request");
    });

    const endpoint = `http://127.0.0.1:${server.address().port}`;
    return {
        endpoint,
        objects,
        requests,
        uri(prefix) {
            const url = new URL(`s3://${BUCKET}/${prefix}`);
            url.search = new URLSearchParams({
                endpoint,
                region: "us-west-2",
                enable_virtual_host_style: "false",
                access_key_id: "fixture-key",
                secret_access_key: "fixture-secret",
            });
            return url.href;
        },
        objectPath: (key) => `/${BUCKET}/${key}`,
        async fail(operation, prefix, status, action) {
            assert.equal(fault, undefined);
            const start = requests.length;
            fault = { operation, prefix, status };
            try {
                const result = await action();
                assert.ok(requests.slice(start).some((entry) =>
                    entry.operation === operation && entry.key.startsWith(prefix) && entry.status === status),
                `the fixture injected ${operation} ${status}`);
                return result;
            } finally {
                fault = undefined;
            }
        },
        async whilePaused(operation, prefix, action, inspect) {
            assert.equal(pause, undefined);
            const start = requests.length;
            const { promise: release, resolve } = Promise.withResolvers();
            const gate = { operation, prefix, release };
            pause = gate;
            let completed = false;
            const result = Promise.resolve().then(action).finally(() => (completed = true));
            const checked = until(`S3 ${operation} arrives`, () => {
                assert.equal(completed, false, `the handler finished before S3 ${operation}: ${JSON.stringify(requests.slice(start))} ${errors.join("; ")}`);
                return gate.entered;
            }).then(async (entry) => {
                await inspect(entry.key);
                assert.equal(completed, false, `the handler finished without waiting for S3 ${operation}`);
            }).finally(() => {
                pause = undefined;
                resolve();
            });
            // Release the storage request on failure and preserve the barrier assertion if HTTP fails too.
            const [barrier, request] = await Promise.allSettled([checked, result]);
            if (barrier.status === "rejected") throw barrier.reason;
            if (request.status === "rejected") throw request.reason;
            return request.value;
        },
    };
}
