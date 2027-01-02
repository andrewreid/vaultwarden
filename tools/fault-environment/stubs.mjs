import { createHash } from "node:crypto";
import { once } from "node:events";
import { createServer as httpServer, request as httpRequest } from "node:http";
import { createServer as httpsServer, request as httpsRequest } from "node:https";
import { connect, createServer as tcpServer } from "node:net";
import { until } from "../standalone-baseline/lib.mjs";
import { ObjectStore, sha256, signature, signedLifetime } from "./object-store.mjs";

const LOOPBACK = "127.0.0.1";

async function listen(server) {
    const sockets = new Set();
    server.on("connection", (socket) => {
        sockets.add(socket);
        socket.on("error", () => {});
        socket.once("close", () => sockets.delete(socket));
    });
    const ready = once(server, "listening");
    server.listen(0, LOOPBACK);
    await ready;
    return {
        port: server.address().port,
        async close() {
            const closed = once(server, "close");
            server.close();
            for (const socket of sockets) socket.destroy();
            await closed;
        },
    };
}

// Docker can reassign an ephemeral published port when an existing container starts again.
// Keep the application's endpoint fixed while letting Docker choose a free port each time.
export async function databaseEndpoint() {
    let port;
    const server = tcpServer((client) => {
        if (port === undefined) return client.destroy();
        const upstream = connect({ port, host: LOOPBACK });
        upstream.on("error", () => client.destroy());
        client.once("close", () => upstream.destroy());
        upstream.once("close", () => client.destroy());
        client.pipe(upstream).pipe(client);
    });
    const listener = await listen(server);
    return { ...listener, forwardTo: (next) => { port = next; } };
}

function controls(...extraModes) {
    return {
        mode: "ok",
        submissions: [],
        fault(mode) {
            if (!["ok", "fail", "hang", ...extraModes].includes(mode)) throw new Error(`Unknown stub mode ${mode}`);
            this.mode = mode;
        },
        record(fields) {
            const item = { ...fields, mode: this.mode };
            this.submissions.push(item);
            return item;
        },
    };
}

// Minimal ESMTP sink. The envelope and full message stay in memory for synthetic inspection.
export async function smtpStub() {
    const stub = controls();
    const server = tcpServer((socket) => {
        let pending = "";
        let envelope = [];
        let message;
        socket.setEncoding("utf8");
        socket.write("220 fault SMTP\r\n");
        socket.on("data", (chunk) => {
            pending += chunk;
            let end;
            while ((end = pending.indexOf("\r\n")) !== -1) {
                const line = pending.slice(0, end);
                pending = pending.slice(end + 2);
                if (message && line !== ".") {
                    message.push(line.startsWith("..") ? line.slice(1) : line);
                    continue;
                }
                if (message) {
                    const { mode, replyDelay } = stub.record({ envelope, message: message.join("\r\n") });
                    message = undefined;
                    envelope = [];
                    if (mode === "hang") return;
                    const reply = mode === "fail" ? "550 fault SMTP rejected DATA\r\n" : "250 queued\r\n";
                    if (replyDelay) setTimeout(() => { if (!socket.destroyed) socket.write(reply); }, replyDelay);
                    else socket.write(reply);
                    continue;
                }
                const command = line.split(/[ :]/, 1)[0].toUpperCase();
                switch (command) {
                    case "EHLO":
                        socket.write("250 fault SMTP\r\n");
                        break;
                    case "MAIL":
                    case "RCPT":
                        envelope.push(line);
                        socket.write("250 OK\r\n");
                        break;
                    case "DATA":
                        message = [];
                        socket.write("354 End with <CRLF>.<CRLF>\r\n");
                        break;
                    case "RSET":
                        envelope = [];
                        socket.write("250 OK\r\n");
                        break;
                    case "QUIT":
                        socket.end("221 bye\r\n");
                        break;
                    default:
                        socket.write("500 Unsupported\r\n");
                }
            }
        });
    });
    return Object.assign(stub, await listen(server));
}

function json(response, status, data) {
    response.writeHead(status, { "Content-Type": "application/json" });
    response.end(JSON.stringify(data));
}

export async function pushStub(tls) {
    const stub = controls();
    const server = httpsServer(tls, async (request, response) => {
        try {
            const body = Buffer.concat(await Array.fromAsync(request)).toString();
            const path = request.url;
            if (request.method !== "POST") return json(response, 405, {});
            if (path === "/identity/connect/token") {
                if (new URLSearchParams(body).get("client_secret") !== "fixture-installation-key") return json(response, 401, {});
                const { mode } = stub.record({ path });
                if (mode === "hang") return;
                if (mode === "fail") return json(response, 503, {});
                return json(response, 200, { access_token: "fixture-push-token", expires_in: 3600 });
            }
            if (request.headers.authorization !== "Bearer fixture-push-token") return json(response, 401, {});
            if (!["/relay/push/register", "/relay/push/send", "/relay/push/delete"].includes(path)) return json(response, 404, {});
            const { payload, deviceId, type } = JSON.parse(body);
            const { mode } = stub.record({ path, item: payload?.id, deviceId, type });
            if (mode === "hang") return;
            json(response, mode === "fail" ? 503 : 200, {});
        } catch {
            response.destroy();
        }
    });
    const listener = await listen(server);
    return Object.assign(stub, listener, { origin: `https://${LOOPBACK}:${listener.port}` });
}

const BUCKET = "fixture-bucket";
const REGION = "us-west-2";
const KEY = "fixture-key";
const SECRET = "fixture-secret";
const MIN_PART = 5 * 1024 * 1024;

const etag = (data) => createHash("md5").update(data).digest("hex");

// Recomputes an AWS Signature Version 4 from the request as it arrived. Returns the S3 error code, if any.
function signatureError(request, url, body, now) {
    const query = url.searchParams;
    const presigned = query.has("X-Amz-Signature");
    const header = /^AWS4-HMAC-SHA256 Credential=([^,]+), ?SignedHeaders=([^,]+), ?Signature=([\da-f]{64})$/
        .exec(request.headers.authorization ?? "");
    if (!presigned && !header) return "AccessDenied";
    const [credential, signedHeaders, claimed] = presigned
        ? ["Credential", "SignedHeaders", "Signature"].map((name) => query.get(`X-Amz-${name}`)) : header.slice(1);
    const time = presigned ? query.get("X-Amz-Date") : request.headers["x-amz-date"];
    if (credential !== `${KEY}/${time?.slice(0, 8)}/${REGION}/s3/aws4_request`) return "InvalidAccessKeyId";
    const payload = presigned ? "UNSIGNED-PAYLOAD" : request.headers["x-amz-content-sha256"];
    if (!["UNSIGNED-PAYLOAD", sha256(body)].includes(payload)) return "XAmzContentSHA256Mismatch";
    const [path, search = ""] = request.url.split("?");
    const expected = signature({ method: request.method, path, search, headers: request.headers, signedHeaders, payload, time, region: REGION, secret: SECRET });
    if (expected !== claimed) return "SignatureDoesNotMatch";
    if (presigned && now >= signedLifetime(url).expiresAt) return "AccessDenied";
}

// Passes a request on as it arrived, with the Host header that its signature covers, and its answer back. Resolves with the
// body of the answer, or with nothing if there was none.
function forward(endpoint, request, body, response) {
    const { protocol, hostname, port } = new URL(endpoint);
    return new Promise((resolve) => {
        const failed = () => {
            response.destroy();
            resolve();
        };
        const relay = (protocol === "https:" ? httpsRequest : httpRequest)({ hostname, port, method: request.method, path: request.url,
            headers: request.headers, setHost: false }, (answer) => {
            const chunks = [];
            response.writeHead(answer.statusCode, answer.headers);
            answer.on("data", (chunk) => chunks.push(chunk));
            answer.on("end", () => resolve(Buffer.concat(chunks)));
            answer.on("error", failed);
            answer.pipe(response);
        });
        relay.on("error", failed);
        relay.end(body);
    });
}

// The S3 endpoint of the replicas. By itself it keeps objects in memory and follows the S3 API for signatures, conditional
// writes, multipart uploads and LIST. With `upstream`, an `s3://` folder on a real server, it only injects faults, and that
// server decides everything else.
//
// The modes `drop` (acknowledges writes without storing them), `keep` (acknowledges deletions without removing anything),
// `unconditional` (ignores If-None-Match), `unconditional-complete` (ignores it when a multipart upload is completed) and
// `replace` (answers 412 and replaces the object anyway) are stores that lie, to prove that the checks notice.
// How a held request can be refused, without an effect
const OUTCOMES = { error: [500, "InternalError"], denied: [403, "AccessDenied"], conflict: [409, "ConditionalRequestConflict"],
    // As other stores answer it, with a code that the client library doesn't know
    contended: [409, "Conflict"], unsupported: [501, "NotImplemented"],
    // With codes that the client library takes for final, whatever the status is
    undecided: [409, "PreconditionFailed"], "no bucket, 409": [409, "NoSuchBucket"],
    broken: [500, "PreconditionFailed"], "no bucket, 500": [500, "NoSuchBucket"] };

export async function s3Stub(upstream) {
    const real = upstream && new ObjectStore(upstream);
    // `now` replaces the clock of the store. `conflicts` makes it refuse a conditional write with 409 when the object is
    // deleted meanwhile, as AWS does. Other stores let such a write in. `versioning` is the state of the bucket.
    // `refuse(operation, key)` returns which of OUTCOMES to refuse a request with, if any.
    const stub = Object.assign(controls("drop", "keep", "unconditional", "unconditional-complete", "replace"),
        { now: undefined, conflicts: true, versioning: undefined, refuse: undefined });
    const objects = new Map();
    const uploads = new Map();
    const conditional = new Set();
    const bucket = real?.bucket ?? BUCKET;
    const root = real?.prefix ? `${real.prefix}/` : "";
    let held;
    let uploadIds = 0;
    const server = httpServer(async (request, response) => {
        let item;
        const xml = (status, body = "", headers = {}) => (item && (item.status = status), response).writeHead(status, { "Content-Type": "application/xml",
            "Content-Length": Buffer.byteLength(body), ...headers }).end(request.method === "HEAD" ? undefined : body);
        const error = (status, code) => xml(status, `<Error><Code>${code}</Code><Message>Fixture</Message></Error>`);
        let pending;
        try {
            const url = new URL(request.url, `http://${LOOPBACK}`);
            const query = url.searchParams;
            const body = Buffer.concat(await Array.fromAsync(request));
            const denied = !`${url.pathname}/`.startsWith(`/${bucket}/`) ? "AccessDenied"
                : !real && signatureError(request, url, body, stub.now ?? Date.now());
            if (denied) return error(403, denied);

            const uploadId = query.get("uploadId");
            const operation = {
                GET: query.get("list-type") === "2" ? "LIST" : query.has("uploads") ? "UPLOADS" : query.has("versioning") ? "VERSIONING" : "GET",
                POST: query.has("uploads") ? "INITIATE" : uploadId && "COMPLETE",
                PUT: uploadId ? "PART" : "PUT",
                DELETE: uploadId ? "ABORT" : "DELETE",
            }[request.method] ?? request.method;
            const key = (["LIST", "UPLOADS"].includes(operation) ? query.get("prefix") : decodeURIComponent(url.pathname).slice(bucket.length + 2)).slice(root.length);
            const condition = request.headers["if-none-match"];
            item = stub.record({ method: request.method, operation, key, condition });
            pending = { key, conflict: false };
            if (condition) conditional.add(pending);
            if (held?.operation === operation && key.startsWith(held.prefix)) {
                const gate = held;
                held = undefined;
                if (gate.answered) {
                    const end = response.end.bind(response);
                    response.end = (...content) => {
                        gate.item = item;
                        gate.released.promise.then((outcome) => outcome === "discard" ? response.destroy() : end(...content));
                        return response;
                    };
                } else {
                    gate.item = item;
                    const outcome = await gate.released.promise;
                    if (outcome === "discard") return response.destroy();
                    if (outcome) return error(...OUTCOMES[outcome]);
                }
            }
            const { mode } = item;
            if (mode === "hang") return;
            if (mode === "fail") return error(403, "AccessDenied");
            const refused = stub.refuse?.(operation, key);
            if (refused) return error(...OUTCOMES[refused]);
            if (mode === "drop" && operation === "PUT") return xml(200, "", { ETag: `"${etag(body)}"` });
            if (mode === "drop" && operation === "COMPLETE") {
                return xml(200, '<CompleteMultipartUploadResult><ETag>"dropped-1"</ETag></CompleteMultipartUploadResult>');
            }
            if (mode === "keep" && operation === "DELETE") return xml(204);
            if (real) {
                if (store.stopped) return response.destroy();
                if (["PUT", "COMPLETE"].includes(operation)) store.created.keys.add(key);
                const answer = await store.track(forward(real.endpoint, request, body, response));
                const started = operation === "INITIATE" && /<UploadId>([^<]+)</.exec(answer)?.[1];
                if (started) store.created.uploads.set(started, key);
                return;
            }

            // Checked and applied in one step, as the store does for concurrent conditional writes
            const write = (bytes, tag, answer) => {
                if (condition === "*" && mode !== "unconditional" && !(mode === "unconditional-complete" && operation === "COMPLETE")) {
                    if (pending.conflict && stub.conflicts) return error(409, "ConditionalRequestConflict");
                    if (objects.has(key)) {
                        if (mode === "replace") objects.set(key, bytes);
                        return error(412, "PreconditionFailed");
                    }
                }
                objects.set(key, bytes);
                xml(200, answer, { ETag: `"${tag}"` });
            };
            const upload = uploads.get(uploadId);
            if (uploadId && upload?.key !== key) return error(404, "NoSuchUpload");
            switch (operation) {
                case "PUT":
                    write(body, etag(body));
                    break;
                case "INITIATE": {
                    const id = `fixture-upload-${++uploadIds}`;
                    uploads.set(id, { key, parts: new Map() });
                    xml(200, `<InitiateMultipartUploadResult><UploadId>${id}</UploadId></InitiateMultipartUploadResult>`);
                    break;
                }
                case "PART": {
                    const part = { body, tag: etag(body) };
                    upload.parts.set(Number(query.get("partNumber")), part);
                    xml(200, "", { ETag: `"${part.tag}"` });
                    break;
                }
                case "COMPLETE": {
                    const named = Array.from(body.toString().matchAll(/<Part>(.*?)<\/Part>/gs), ([, part]) => ({
                        number: Number(/<PartNumber>(\d+)</.exec(part)?.[1]), tag: /<ETag>([^<]*)</.exec(part)?.[1].replaceAll(/"|&quot;/g, ""),
                    }));
                    if (named.some(({ number }, i) => i && number <= named[i - 1].number)) return error(400, "InvalidPartOrder");
                    const parts = named.map(({ number }) => upload.parts.get(number));
                    if (!parts.length || parts.some((part, i) => part?.tag !== named[i].tag)) return error(400, "InvalidPart");
                    if (parts.slice(0, -1).some((part) => part.body.length < MIN_PART)) return error(400, "EntityTooSmall");
                    const tag = `${etag(Buffer.concat(parts.map((part) => Buffer.from(part.tag, "hex"))))}-${parts.length}`;
                    write(Buffer.concat(parts.map((part) => part.body)), tag,
                        `<CompleteMultipartUploadResult><ETag>"${tag}"</ETag></CompleteMultipartUploadResult>`);
                    if (response.statusCode === 200) uploads.delete(uploadId);
                    break;
                }
                case "ABORT":
                    uploads.delete(uploadId);
                    xml(204);
                    break;
                case "GET":
                case "HEAD": {
                    const object = objects.get(key);
                    if (!object) return error(404, "NoSuchKey");
                    response.writeHead(200, { "Content-Length": object.length, ETag: `"${etag(object)}"`,
                        "Last-Modified": "Mon, 01 Jan 2024 00:00:00 GMT" });
                    response.end(request.method === "HEAD" ? undefined : object);
                    break;
                }
                case "DELETE":
                    if (objects.delete(key)) for (const other of conditional) if (other.key === key) other.conflict = true;
                    xml(204);
                    break;
                case "LIST":
                    xml(200, `<ListBucketResult><IsTruncated>false</IsTruncated>${[...objects].filter(([name]) => name.startsWith(key))
                        .sort(([a], [b]) => a < b ? -1 : 1).map(([name, bytes]) => `<Contents><Key>${name}</Key><Size>${bytes.length}</Size>`
                            + "<LastModified>2024-01-01T00:00:00Z</LastModified></Contents>").join("")}</ListBucketResult>`);
                    break;
                case "VERSIONING":
                    xml(200, `<VersioningConfiguration>${stub.versioning ? `<Status>${stub.versioning}</Status>` : ""}</VersioningConfiguration>`);
                    break;
                case "UPLOADS":
                    xml(200, `<ListMultipartUploadsResult><IsTruncated>false</IsTruncated>${[...uploads].filter(([, entry]) => entry.key.startsWith(key))
                        .map(([id, entry]) => `<Upload><Key>${entry.key}</Key><UploadId>${id}</UploadId></Upload>`).join("")}</ListMultipartUploadsResult>`);
                    break;
                default:
                    xml(405);
            }
        } catch {
            response.destroy();
        } finally {
            conditional.delete(pending);
        }
    });
    const listener = await listen(server);
    const endpoint = `http://${LOOPBACK}:${listener.port}`;
    // The value of a folder setting. `direct` names the real server itself, without the faults in between.
    const folder = (name, { direct } = {}) => `s3://${bucket}/${root}${name}?` + new URLSearchParams({
        endpoint: direct ? real.endpoint : endpoint, region: real?.region ?? REGION, access_key_id: real?.accessKey ?? KEY,
        secret_access_key: real?.secret ?? SECRET, enable_virtual_host_style: "false",
        ...(real && { default_storage_class: real.storageClass }),
    });
    // Holds the next matching request after it arrived in full and before it takes effect. Release it to let it
    // continue, release("discard") to lose it, or release with one of OUTCOMES to refuse it.
    // With `answered` it takes effect first and only its answer is held, which release("discard") loses. Not for a real server.
    const hold = (operation, prefix, { answered = false } = {}) => {
        if (held) throw new Error("Another S3 request is already being held");
        if (answered && real) throw new Error("The answer of a real server isn't held");
        const gate = { operation, prefix, answered, released: Promise.withResolvers() };
        held = gate;
        return {
            arrived: () => until(`S3 ${operation} ${prefix} arrives`, () => gate.item, 10_000).catch((error) => {
                held = undefined;
                throw error;
            }),
            // `status` is what it was answered with, once it was
            get item() { return gate.item; },
            release(outcome) {
                if (held === gate) held = undefined;
                gate.released.resolve(outcome);
            },
        };
    };
    // What is stored, asked from the store itself
    const store = new ObjectStore(folder("", { direct: Boolean(real) }));
    return Object.assign(stub, listener, { endpoint, folder, objects, uploads, hold, store, real: Boolean(real),
        async close() {
            try {
                if (real) await store.cleanup("");
            } finally {
                await listener.close();
            }
        } });
}
