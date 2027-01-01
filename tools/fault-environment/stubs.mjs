import { createHash, createHmac } from "node:crypto";
import { once } from "node:events";
import { createServer as httpServer } from "node:http";
import { createServer as httpsServer } from "node:https";
import { connect, createServer as tcpServer } from "node:net";
import { until } from "../standalone-baseline/lib.mjs";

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
                    const { mode } = stub.record({ envelope, message: message.join("\r\n") });
                    message = undefined;
                    envelope = [];
                    if (mode === "hang") return;
                    socket.write(mode === "fail" ? "550 fault SMTP rejected DATA\r\n" : "250 queued\r\n");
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

const digest = (data) => createHash("sha256").update(data).digest("hex");
const hmac = (key, data) => createHmac("sha256", key).update(data).digest();

// Recomputes an AWS Signature Version 4 from the request as it arrived. Returns the S3 error code, if any.
// https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html and sigv4-query-string-auth.html
function signatureError(request, url, body, now) {
    const query = url.searchParams;
    const presigned = query.has("X-Amz-Signature");
    const header = /^AWS4-HMAC-SHA256 Credential=([^,]+), ?SignedHeaders=([^,]+), ?Signature=([\da-f]{64})$/
        .exec(request.headers.authorization ?? "");
    if (!presigned && !header) return "AccessDenied";
    const [credential, signedHeaders, signature] = presigned
        ? ["Credential", "SignedHeaders", "Signature"].map((name) => query.get(`X-Amz-${name}`)) : header.slice(1);
    const time = presigned ? query.get("X-Amz-Date") : request.headers["x-amz-date"];
    const day = time?.slice(0, 8);
    const scope = `${day}/${REGION}/s3/aws4_request`;
    if (credential !== `${KEY}/${scope}`) return "InvalidAccessKeyId";
    const payload = presigned ? "UNSIGNED-PAYLOAD" : request.headers["x-amz-content-sha256"];
    if (!["UNSIGNED-PAYLOAD", digest(body)].includes(payload)) return "XAmzContentSHA256Mismatch";

    const [path, search = ""] = request.url.split("?");
    // Whatever the client left unencoded, such as the slashes of a prefix, is encoded in what it signs.
    const encode = (part) => encodeURIComponent(decodeURIComponent(part)).replace(/[!'()*]/g, (c) => `%${c.charCodeAt().toString(16).toUpperCase()}`);
    const canonicalQuery = search.split("&").filter((pair) => pair && !pair.startsWith("X-Amz-Signature="))
        .map((pair) => `${encode(pair.split("=")[0])}=${encode(pair.slice(pair.split("=")[0].length + 1))}`).sort().join("&");
    const headers = signedHeaders.split(";").map((name) => `${name}:${request.headers[name]?.trim()}\n`).join("");
    const canonical = [request.method, path, canonicalQuery, headers, signedHeaders, payload].join("\n");
    const toSign = ["AWS4-HMAC-SHA256", time, scope, digest(canonical)].join("\n");
    const key = [day, REGION, "s3", "aws4_request"].reduce(hmac, `AWS4${SECRET}`);
    if (hmac(key, toSign).toString("hex") !== signature) return "SignatureDoesNotMatch";

    const signedAt = Date.parse(time.replace(/^(....)(..)(..)T(..)(..)(..)Z$/, "$1-$2-$3T$4:$5:$6Z"));
    if (presigned && now >= signedAt + Number(query.get("X-Amz-Expires")) * 1000) return "AccessDenied";
}

// Conditional writes, LIST and multipart follow the S3 API. `drop` acknowledges writes without storing them and `keep`
// acknowledges deletes without removing anything: a store that lies, to prove that the checks notice.
export async function s3Stub() {
    const stub = Object.assign(controls("drop", "keep"), { clockOffsetMs: 0, uploads: new Map() });
    const objects = new Map();
    let held;
    let uploadIds = 0;
    const server = httpServer(async (request, response) => {
        const xml = (status, body = "", headers = {}) => response.writeHead(status, { "Content-Type": "application/xml",
            "Content-Length": Buffer.byteLength(body), ...headers }).end(request.method === "HEAD" ? undefined : body);
        const error = (status, code) => xml(status, `<Error><Code>${code}</Code><Message>Fixture</Message></Error>`);
        try {
            const url = new URL(request.url, `http://${LOOPBACK}`);
            const query = url.searchParams;
            const list = request.method === "GET" && query.get("list-type") === "2";
            const key = list ? query.get("prefix") : url.pathname.slice(BUCKET.length + 2);
            const body = Buffer.concat(await Array.fromAsync(request));
            const denied = `${url.pathname}/`.startsWith(`/${BUCKET}/`)
                ? signatureError(request, url, body, Date.now() + stub.clockOffsetMs) : "AccessDenied";
            if (denied) return error(403, denied);

            const uploadId = query.get("uploadId");
            const operation = list ? "LIST" : request.method === "POST" && query.has("uploads") ? "INITIATE"
                : request.method === "POST" && uploadId ? "COMPLETE" : request.method === "PUT" && uploadId ? "PART"
                : request.method === "DELETE" && uploadId ? "ABORT" : request.method;
            const condition = request.headers["if-none-match"];
            const item = stub.record({ method: request.method, operation, key, condition });
            if (held?.operation === operation && key.startsWith(held.prefix)) {
                const gate = held;
                held = undefined;
                gate.item = item;
                if (await gate.released.promise === "discard") return response.destroy();
            }
            const { mode } = item;
            if (mode === "hang") return;
            if (mode === "fail") return error(403, "AccessDenied");

            const write = (bytes, answer) => {
                // Checked and applied in one step, as the store does for concurrent conditional writes.
                if (condition === "*" && objects.has(key)) return error(412, "PreconditionFailed");
                if (mode !== "drop") objects.set(key, bytes);
                xml(200, answer, { ETag: '"fixture-etag"' });
            };
            const upload = stub.uploads.get(uploadId);
            if (uploadId && upload?.key !== key) return error(404, "NoSuchUpload");
            switch (operation) {
                case "PUT":
                    write(body);
                    break;
                case "INITIATE": {
                    const id = `fixture-upload-${++uploadIds}`;
                    stub.uploads.set(id, { key, parts: new Map() });
                    xml(200, `<InitiateMultipartUploadResult><UploadId>${id}</UploadId></InitiateMultipartUploadResult>`);
                    break;
                }
                case "PART":
                    upload.parts.set(Number(query.get("partNumber")), body);
                    xml(200, "", { ETag: '"fixture-etag"' });
                    break;
                case "COMPLETE":
                    write(Buffer.concat(Array.from(body.toString().matchAll(/<PartNumber>(\d+)</g), ([, part]) => upload.parts.get(Number(part)))),
                        '<CompleteMultipartUploadResult><ETag>"fixture-etag"</ETag></CompleteMultipartUploadResult>');
                    if (response.statusCode === 200) stub.uploads.delete(uploadId);
                    break;
                case "ABORT":
                    stub.uploads.delete(uploadId);
                    xml(204);
                    break;
                case "GET":
                case "HEAD": {
                    const object = objects.get(key);
                    if (!object) return error(404, "NoSuchKey");
                    response.writeHead(200, { "Content-Length": object.length, ETag: '"fixture-etag"',
                        "Last-Modified": "Mon, 01 Jan 2024 00:00:00 GMT" });
                    response.end(request.method === "HEAD" ? undefined : object);
                    break;
                }
                case "DELETE":
                    if (mode !== "keep") objects.delete(key);
                    response.writeHead(204).end();
                    break;
                case "LIST":
                    xml(200, `<ListBucketResult><IsTruncated>false</IsTruncated>${[...objects].filter(([name]) => name.startsWith(key))
                        .sort(([a], [b]) => a < b ? -1 : 1).map(([name, bytes]) => `<Contents><Key>${name}</Key><Size>${bytes.length}</Size>`
                            + "<LastModified>2024-01-01T00:00:00Z</LastModified></Contents>").join("")}</ListBucketResult>`);
                    break;
                default:
                    response.writeHead(405).end();
            }
        } catch {
            response.destroy();
        }
    });
    const listener = await listen(server);
    const endpoint = `http://${LOOPBACK}:${listener.port}`;
    const folder = (prefix) => `s3://${BUCKET}/${prefix}?` + new URLSearchParams({
        endpoint, region: REGION, access_key_id: KEY, secret_access_key: SECRET,
        enable_virtual_host_style: "false",
    });
    // Holds the next matching request after it arrived in full and before it takes effect. Release it to let it
    // continue, or release("discard") to lose it.
    const hold = (operation, prefix) => {
        if (held) throw new Error("Another S3 request is already being held");
        const gate = { operation, prefix, released: Promise.withResolvers() };
        held = gate;
        return {
            arrived: () => until(`S3 ${operation} ${prefix} arrives`, () => gate.item, 10_000).catch((error) => {
                held = undefined;
                throw error;
            }),
            release(outcome) {
                if (held === gate) held = undefined;
                gate.released.resolve(outcome);
            },
        };
    };
    return Object.assign(stub, listener, { endpoint, folder, objects, hold });
}
