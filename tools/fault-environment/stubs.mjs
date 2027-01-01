import { once } from "node:events";
import { createServer as httpServer } from "node:http";
import { createServer as httpsServer } from "node:https";
import { connect, createServer as tcpServer } from "node:net";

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
    let paused = false;
    const peers = new Map();
    const forward = (client, upstream) => client.pipe(upstream).pipe(client);
    const server = tcpServer((client) => {
        if (port === undefined) return client.destroy();
        const upstream = connect({ port, host: LOOPBACK });
        upstream.on("error", () => client.destroy());
        client.once("close", () => upstream.destroy());
        upstream.once("close", () => client.destroy());
        peers.set(client, upstream);
        client.once("close", () => peers.delete(client));
        if (!paused) forward(client, upstream);
    });
    const listener = await listen(server);
    return {
        ...listener,
        forwardTo: (next) => { port = next; },
        setPaused(next) {
            paused = next;
            for (const [client, upstream] of peers) {
                if (paused) {
                    client.unpipe(upstream);
                    upstream.unpipe(client);
                } else if (!client.destroyed && !upstream.destroyed) {
                    forward(client, upstream);
                }
            }
        },
    };
}

function controls() {
    return {
        mode: "ok",
        submissions: [],
        fault(mode) {
            if (!["ok", "fail", "hang"].includes(mode)) throw new Error(`Unknown stub mode ${mode}`);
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

export async function s3Stub() {
    const stub = controls();
    const objects = new Map();
    const server = httpServer(async (request, response) => {
        try {
            const url = new URL(request.url, `http://${LOOPBACK}`);
            const key = url.pathname.slice(BUCKET.length + 2);
            const auth = request.headers.authorization;
            const credential = url.searchParams.get("X-Amz-Credential");
            const scope = `/${REGION}/s3/aws4_request`;
            const signed = (auth?.startsWith(`AWS4-HMAC-SHA256 Credential=${KEY}/`) && auth.includes(scope)) ||
                (credential?.startsWith(`${KEY}/`) && credential.endsWith(scope) && url.searchParams.has("X-Amz-Signature"));
            if (!url.pathname.startsWith(`/${BUCKET}/`) || !signed) {
                response.writeHead(403).end();
                return;
            }
            const body = Buffer.concat(await Array.fromAsync(request));
            const { mode } = stub.record({ method: request.method, key });
            if (mode === "hang") return;
            if (mode === "fail") {
                response.writeHead(403, { "Content-Type": "application/xml" });
                response.end("<Error><Code>AccessDenied</Code><Message>Fixture fault</Message></Error>");
                return;
            }
            switch (request.method) {
                case "PUT":
                    objects.set(key, body);
                    response.writeHead(200, { ETag: '"fixture-etag"' }).end();
                    break;
                case "GET":
                case "HEAD": {
                    const object = objects.get(key);
                    if (!object) {
                        response.writeHead(404, { "Content-Type": "application/xml" });
                        response.end("<Error><Code>NoSuchKey</Code></Error>");
                        return;
                    }
                    response.writeHead(200, { "Content-Length": object.length, ETag: '"fixture-etag"',
                        "Last-Modified": "Mon, 01 Jan 2024 00:00:00 GMT" });
                    response.end(request.method === "HEAD" ? undefined : object);
                    break;
                }
                case "DELETE":
                    objects.delete(key);
                    response.writeHead(204).end();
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
        endpoint, region: REGION, access_key_id: KEY, secret_access_key: "fixture-secret",
        enable_virtual_host_style: "false",
    });
    return Object.assign(stub, listener, { endpoint, folder, objects });
}
