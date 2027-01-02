// Drives a real vaultwarden process as a client would, over HTTP and WebSocket, and records what it answers.
// Only what Node.js ships with is used, so there is nothing to install.

import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve as resolvePath } from "node:path";
import { after } from "node:test";

const TIMEOUT_MS = 15_000;

export function boundedFetch(url, options) {
    const deadline = AbortSignal.timeout(TIMEOUT_MS);
    const signal = options?.signal ? AbortSignal.any([options.signal, deadline]) : deadline;
    return fetch(url, { ...options, signal });
}

// The client the requests identify as: the web vault that docker/DockerSettings.yaml pins at the baseline.
export const CLIENT_VERSION = "2026.11.5";

// Set to run the client fixtures against a server that is already running, such as one replica of several.
export const EXTERNAL_URL = process.env.VW_BASELINE_URL?.replace(/\/$/, "");
// A backend URL can differ from the shared origin that its responses advertise.
const EXTERNAL_DOMAIN = EXTERNAL_URL && process.env.VW_BASELINE_DOMAIN?.replace(/\/$/, "");
// Absolute, as the server runs in another folder than the caller
const BINARY = process.env.VW_BASELINE_BIN && resolvePath(process.env.VW_BASELINE_BIN);

// Everything the server is configured with. The environment of the caller isn't passed on, and the server runs in its
// data folder so that it doesn't load a `.env` either. Everything else is at its default.
const BASE_ENV = {
    ROCKET_ADDRESS: "127.0.0.1",
    // The API only, the web vault isn't part of this repository
    WEB_VAULT_ENABLED: "false",
    // Opens /admin/diagnostics/config, which reports the effective configuration, on the loopback address
    DISABLE_ADMIN_TOKEN: "true",
    // All requests come from one address, more often than the defaults allow
    LOGIN_RATELIMIT_MAX_BURST: "1000",
    UNAUTHENTICATED_RATELIMIT_MAX_BURST: "1000",
    // The jobs only log that they run at this level
    LOG_LEVEL: "info,vaultwarden=debug",
    TZ: "UTC",
};

// For the database client libraries, which may need to find their files.
const PASSED_ENV = ["PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "MARIADB_PLUGIN_DIR"];

// Polls `check` until it returns something truthy, which it has to do before the timeout.
export async function until(description, check, timeout = TIMEOUT_MS) {
    const deadline = performance.now() + timeout;
    for (;;) {
        const result = await check();
        const late = performance.now() > deadline;
        if (result && !late) return result;
        if (late) throw new Error(`Timed out waiting until ${description}`);
        await new Promise((resolve) => setTimeout(resolve, 25));
    }
}

// Gives up on `promise` after a while, so that a server that doesn't answer can't hold up the run.
function within(description, promise) {
    let timer;
    const expired = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(`Timed out: ${description}`)), TIMEOUT_MS);
    });
    return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

// The order of the keys of a JSON object means nothing, so it must not show in a comparison.
function sortKeys(value) {
    if (Array.isArray(value)) return value.map(sortKeys);
    if (value === null || typeof value !== "object") return value;
    return Object.fromEntries(Object.keys(value).sort().map((key) => [key, sortKeys(value[key])]));
}

// Nothing holds the port until the server binds it, so another process can take it in between. The server then exits with
// this, and is started again on another port.
const PORT_TAKEN = "Address already in use";
const PORT_ATTEMPTS = 5;

async function freePort() {
    const server = createServer();
    await new Promise((resolve, reject) => server.once("error", reject).listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    await new Promise((resolve) => server.close(resolve));
    return port;
}

// Servers that are running and their folders, for when the run ends without stopping them
const children = new Set();
const dataFolders = new Set();
process.once("exit", () => {
    children.forEach((child) => child.kill("SIGKILL"));
    dataFolders.forEach((folder) => rmSync(folder, { recursive: true, force: true, maxRetries: 3 }));
});
for (const signal of ["SIGINT", "SIGTERM"]) {
    // A program that handles the signal itself, such as the fault environment, decides when to exit
    process.once(signal, () => process.listenerCount(signal) === 0 && process.exit(1));
}

export class Server {
    log = "";
    #child;
    #dataFolder;

    get dataFolder() {
        return this.#dataFolder;
    }

    // How the process ended, if it did so by itself
    get exitCode() {
        return this.#child?.exitCode;
    }

    // Starts a server on an empty data folder. `env` adds to or replaces the baseline configuration. `onCreated` gets the
    // server before its process starts, for what it does before it is ready.
    static async start(env = {}, onCreated = () => {}) {
        const server = new Server();
        onCreated(server);
        if (EXTERNAL_URL) {
            server.url = EXTERNAL_URL;
            return server;
        }
        server.#dataFolder = mkdtempSync(join(tmpdir(), "vw-baseline-"));
        dataFolders.add(server.#dataFolder);
        try {
            for (let attempt = 1; ; attempt++) {
                server.port = await freePort();
                server.url = `http://127.0.0.1:${server.port}`;
                try {
                    await server.#launch(env);
                    return server;
                } catch (e) {
                    if (attempt === PORT_ATTEMPTS || !server.log.includes(PORT_TAKEN)) throw e;
                }
                rmSync(server.#dataFolder, { recursive: true, force: true });
                mkdirSync(server.#dataFolder);
            }
        } catch (e) {
            await server.stop();
            throw e;
        }
    }

    async #launch(env) {
        if (!BINARY) throw new Error("VW_BASELINE_BIN isn't set, see run.sh");
        this.log = "";
        const child = spawn(BINARY, [], {
            cwd: this.#dataFolder,
            env: {
                ...Object.fromEntries(PASSED_ENV.map((key) => [key, process.env[key]]).filter(([, value]) => value)),
                ...BASE_ENV,
                DATA_FOLDER: this.#dataFolder,
                ROCKET_PORT: String(this.port),
                DOMAIN: this.url,
                ...(process.env.VW_BASELINE_DATABASE_URL && { DATABASE_URL: process.env.VW_BASELINE_DATABASE_URL }),
                ...env,
            },
            stdio: ["ignore", "pipe", "pipe"],
        });
        this.#child = child;
        // What an earlier process still had in its pipes doesn't belong to the log of this one
        const record = (data) => this.#child === child && (this.log += data);
        child.on("error", record);
        children.add(child);
        child.once("exit", () => children.delete(child));
        // Only after this is all that it wrote in the log
        const closed = new Promise((resolve) => child.once("close", resolve));
        child.stdout.on("data", record);
        child.stderr.on("data", record);

        await until("the server answers", async () => {
            if (child.exitCode !== null || child.signalCode !== null || child.pid === undefined) {
                await closed;
                throw new Error(`The server exited:\n${this.log}`);
            }
            // Whatever answers at the address may be another process that has the port, until this one says that it does
            if (!this.log.includes("Rocket has launched from ")) return false;
            const prefix = env.DOMAIN ? new URL(env.DOMAIN).pathname.replace(/\/$/, "") : "";
            return fetch(`${this.url}${prefix}/alive`, { signal: AbortSignal.timeout(TIMEOUT_MS) }).then((r) => r.ok, () => false);
        }, 60_000).catch((e) => {
            throw new Error(`${e.message}\n${this.log}`);
        });
    }

    // Starts it again on the same data, address and database.
    async restart(env = {}) {
        await this.terminate();
        await this.#launch(env);
    }

    signal(signal) {
        if (!this.#child?.kill(signal)) throw new Error(`Could not send ${signal} to the server`);
    }

    get pid() {
        return this.#child?.pid && this.#child.exitCode === null && this.#child.signalCode === null ? this.#child.pid : undefined;
    }

    // Stop the process but keep its folder and address for a later restart.
    async terminate(signal = "SIGTERM") {
        const child = this.#child;
        if (child?.pid === undefined || child.exitCode !== null || child.signalCode !== null) return;
        const exited = new Promise((resolve) => child.once("exit", resolve));
        child.kill(signal);
        if (signal === "SIGTERM") child.kill("SIGCONT");
        const force = setTimeout(() => child.kill("SIGKILL"), TIMEOUT_MS);
        try {
            await until("the server exits", () => child.exitCode !== null || child.signalCode !== null, TIMEOUT_MS + 5_000);
            await exited;
            return { exitCode: child.exitCode, signal: child.signalCode };
        } finally {
            clearTimeout(force);
        }
    }

    async stop() {
        await this.terminate();
        if (!this.#dataFolder) return;
        rmSync(this.#dataFolder, { recursive: true, force: true });
        dataFolders.delete(this.#dataFolder);
    }
}

// One server for all tests of a file, started by the first that needs it: when none runs, nothing would stop it.
export function sharedServer() {
    let server;
    after(async () => (await server)?.stop());
    return () => (server ??= Server.start());
}

// Stands in for what a client encrypts. The server stores it without being able to read it, so it only has the form
// of an `AesCbc256_HmacSha256_B64` string: it is derived from its label and doesn't decrypt to anything.
export function encrypted(label) {
    const bytes = (part, length) => createHash("sha512").update(`${part}:${label}`).digest().subarray(0, length);
    return `2.${[bytes("iv", 16), bytes("ct", 32), bytes("mac", 32)].map((b) => b.toString("base64")).join("|")}`;
}

// Stands in for what a client derives from a master password.
export const PASSWORD_HASH = createHash("sha256").update("synthetic master password").digest("base64");
const PUBLIC_KEY = Buffer.from("synthetic public key").toString("base64");
const KDF = { kdfType: 0, iterations: 600_000 };

// The headers that are part of every recorded answer: what it is, and whether a proxy or a client may keep it.
const RECORDED_HEADERS = ["cache-control", "content-type"];

// How the server writes a date
export const serverDate = (date) => date.toISOString().replace("Z", "000Z");

// Every call made through the devices of one recorder, in order, with the answers.
export class Recorder {
    calls = [];

    constructor(server) {
        this.server = server;
        // The accounts of earlier runs may still be in the database
        this.suffix = randomBytes(4).toString("hex");
        this.started = Date.now();
        // For the dates that a client chooses
        this.inOneWeek = new Date(this.started + 7 * 24 * 3600 * 1000);
    }

    async call(name, method, path, { token, headers, json, form, multipart, redirect, signal } = {}) {
        const response = await boundedFetch(path.startsWith("http") ? path : this.server.url + path, {
            method,
            redirect,
            signal,
            headers: {
                "Bitwarden-Client-Name": "web",
                "Bitwarden-Client-Version": CLIENT_VERSION,
                "Device-Type": "9",
                ...(token && { Authorization: `Bearer ${token}` }),
                ...(json !== undefined && { "Content-Type": "application/json" }),
                ...headers,
            },
            body: json !== undefined ? JSON.stringify(json) : form ? new URLSearchParams(form) : multipart,
        });
        const text = await response.text();
        let body = text;
        if (response.headers.get("content-type")?.includes("json")) body = sortKeys(JSON.parse(text));
        const recorded = Object.fromEntries(RECORDED_HEADERS.map((header) => [header, response.headers.get(header)]));
        const retryAfter = response.headers.get("retry-after");
        if (retryAfter !== null) recorded["retry-after"] = retryAfter;
        this.calls.push({ name, request: `${method} ${path}`, status: response.status, headers: recorded, body });
        return { status: response.status, headers: recorded, body };
    }

    device(account, name) {
        return new Device(this, account, name);
    }

    account(name) {
        return { name, email: `${name}-${this.suffix}@baseline.example` };
    }
}

// An account logged in on one device.
export class Device {
    constructor(recorder, account, name) {
        this.recorder = recorder;
        this.account = account;
        this.name = name;
        this.id = crypto.randomUUID();
    }

    call(method, path, json, options) {
        return this.recorder.call(`${this.account.name} ${this.name}`, method, path, {
            token: this.token,
            json,
            ...options,
        });
    }

    // Calls that have to succeed for the rest of a fixture to make sense.
    async ok(...args) {
        const { status, body } = await this.call(...args);
        if (status >= 300) throw new Error(`${args[0]} ${args[1]}: ${status} ${JSON.stringify(body)}`);
        return body;
    }

    async register() {
        const { email, name } = this.account;
        const token = await this.ok("POST", "/identity/accounts/register/send-verification-email", { email, name });
        return this.ok("POST", "/identity/accounts/register/finish", {
            email,
            emailVerificationToken: token,
            masterPasswordHint: null,
            userAsymmetricKeys: { publicKey: PUBLIC_KEY, encryptedPrivateKey: encrypted("private key") },
            masterPasswordAuthentication: { kdf: KDF, salt: email, masterPasswordAuthenticationHash: PASSWORD_HASH },
            masterPasswordUnlock: { kdf: KDF, salt: email, masterKeyWrappedUserKey: encrypted("user key") },
        });
    }

    tokenRequest(form) {
        return this.call("POST", "/identity/connect/token", undefined, { token: undefined, form });
    }

    async login(password = PASSWORD_HASH, deviceType = "9") {
        const answer = await this.tokenRequest({
            grant_type: "password",
            username: this.account.email,
            password,
            scope: "api offline_access",
            client_id: "web",
            deviceType,
            deviceIdentifier: this.id,
            deviceName: this.name,
        });
        this.#use(answer);
        return answer;
    }

    async refresh(refresh_token = this.refreshToken) {
        const answer = await this.tokenRequest({ grant_type: "refresh_token", client_id: "web", refresh_token });
        this.#use(answer);
        return answer;
    }

    #use({ status, body }) {
        if (status !== 200) return;
        this.token = body.access_token;
        this.refreshToken = body.refresh_token;
    }

    hub(t) {
        return Hub.connect(t, `${this.recorder.server.url}/notifications/hub?access_token=${this.token}`);
    }

    upload(path, name, content) {
        const multipart = new FormData();
        multipart.append("data", new Blob([content]), name);
        return this.call("POST", path, undefined, { multipart });
    }
}

// A registered account, logged in on its first device.
export async function signUp(recorder, name) {
    const device = recorder.device(recorder.account(name), "first");
    await device.register();
    await device.login();
    if (!device.token) throw new Error(`${name} couldn't log in: ${JSON.stringify(recorder.calls.at(-1))}`);
    return device;
}

// A SignalR client for either notification hub.
export class Hub {
    #messages = [];
    #socket;
    #waiters = [];

    // It is closed at the end of the test `t`, whether that passes or not.
    static async connect(t, url) {
        const hub = new Hub();
        const socket = new WebSocket(url.replace(/^http/, "ws"));
        hub.#socket = socket;
        t.after(() => socket.close());
        socket.binaryType = "arraybuffer";
        socket.onmessage = ({ data }) => {
            const waiting=hub.#waiters.shift();
            if(waiting)waiting.deliver(data);else hub.#messages.push(data);
        };
        const name = url.split("?")[0];
        await within(`connecting to ${name}`, new Promise((resolve, reject) => {
            socket.onopen = resolve;
            socket.onerror = () => reject(new Error(`Couldn't connect to ${name}`));
        }));
        socket.send('{"protocol":"messagepack","version":1}\x1e');
        hub.handshake = (await hub.nextFrame("the hub answers the handshake")).toString();
        return hub;
    }

    sendFrame(frame) {
        this.#socket.send(frame);
    }

    get hasPendingFrame() {
        return this.#messages.length !== 0;
    }

    async nextFrame(description = "the hub sends a message", timeout) {
        // Thousands of independent clients must not poll on the SQL proxy's event loop every 25 ms.
        const frame = this.#messages.length ? this.#messages.shift() : await new Promise((resolve,reject)=>{
            const waiting={deliver:(data)=>{clearTimeout(timer);resolve(data);}};
            const timer=setTimeout(()=>{
                this.#waiters=this.#waiters.filter((entry)=>entry!==waiting);
                reject(new Error(`Timed out waiting until ${description}`));
            },timeout??TIMEOUT_MS);
            this.#waiters.push(waiting);
        });
        if (!(frame instanceof ArrayBuffer)) throw new Error("Expected a binary WebSocket frame");
        return Buffer.from(frame);
    }

    // The next message, decoded.
    async next(timeout) {
        return decodeMessage(await this.nextFrame(undefined, timeout));
    }

    // Every message up to and including the first that satisfies `last`. Messages to one connection keep their order,
    // so an event that is caused last proves that nothing else is still on its way.
    async through(last) {
        const messages = [];
        do messages.push(await this.next());
        while (!last(messages.at(-1)));
        return messages;
    }

    // Collect messages received before the SignalR keep-alive echo, without an HTTP write.
    async throughKeepAlive() {
        this.#socket.send(Uint8Array.of(2, 0x91, 6));
        return (await this.through((message) => message[0] === 6)).slice(0, -1);
    }
}

// The status a hub answers a WebSocket upgrade with.
export function upgradeStatus(url, headers = {}) {
    return new Promise((resolve, reject) => {
        const { request: send } = url.startsWith("https:") ? https : http;
        const request = send(url, {
            agent: false,
            signal: AbortSignal.timeout(TIMEOUT_MS),
            headers: {
                Connection: "Upgrade",
                Upgrade: "websocket",
                "Sec-WebSocket-Version": "13",
                "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
                ...headers,
            },
        });
        request.on("response", (response) => {
            response.destroy();
            resolve(response.statusCode);
        });
        request.on("upgrade", (response, socket) => {
            socket.destroy();
            resolve(response.statusCode);
        });
        request.on("error", reject);
        request.end();
    });
}

// Decodes a message of the SignalR MessagePack protocol: its length, then its MessagePack value.
export function decodeMessage(buffer, visitScalar = () => {}) {
    let offset = 0;
    let length = 0;
    for (let shift = 0; ; shift += 7) {
        const byte = buffer[offset++];
        length += (byte & 0x7f) * 2 ** shift;
        if (!(byte & 0x80)) break;
    }
    if (length !== buffer.length - offset) throw new Error(`The message has ${buffer.length - offset} bytes, not ${length}`);

    const take = (count) => buffer.subarray(offset, (offset += count));
    const uint = (bytes) => Number(BigInt(`0x${take(bytes).toString("hex")}`));
    const array = (count) => Array.from({ length: count }, value);
    const map = (count) => sortKeys(Object.fromEntries(Array.from({ length: count }, () => [value(), value()])));
    const string = (count) => {
        const bytes = take(count);
        const decoded = bytes.toString();
        visitScalar(decoded, bytes);
        return decoded;
    };
    const timestamp = () => {
        // The 64-bit format: 30 bits of nanoseconds, then 34 bits of seconds
        const type = take(1).readInt8();
        if (type !== -1) throw new Error(`Unexpected extension type ${type}`);
        const bytes = take(8);
        const bits = bytes.readBigUInt64BE();
        const seconds = new Date(Number(bits & 0x3ffffffffn) * 1000).toISOString().slice(0, 19);
        const decoded = `${seconds}.${String((bits >> 34n) / 1000n).padStart(6, "0")}Z`;
        visitScalar(decoded, bytes);
        return decoded;
    };
    function value() {
        const type = take(1)[0];
        if (type <= 0x7f) return type;
        if (type <= 0x8f) return map(type & 0x0f);
        if (type <= 0x9f) return array(type & 0x0f);
        if (type <= 0xbf) return string(type & 0x1f);
        switch (type) {
            case 0xc0: return null;
            case 0xc2: return false;
            case 0xc3: return true;
            case 0xcc: return uint(1);
            case 0xcd: return uint(2);
            case 0xce: return uint(4);
            case 0xd7: return timestamp();
            case 0xd9: return string(uint(1));
            case 0xda: return string(uint(2));
            case 0xdc: return array(uint(2));
            case 0xde: return map(uint(2));
            default: throw new Error(`Unexpected MessagePack type 0x${type.toString(16)}`);
        }
    }
    const message = value();
    if (offset !== buffer.length) throw new Error("Unexpected data after the message");
    return message;
}

// Replaces what differs between two runs with placeholders. Ids are numbered in the order they appear in, so that a
// fixture still shows which of them are the same. A date is only replaced when it is one of this run, or one that the
// client chose. Any other stays as it is, and doesn't match.
export function normalize(value, recorder) {
    const seen = { uuid: [], file: [], accessId: [] };
    const numbered = (kind) => (match) => {
        if (!seen[kind].includes(match)) seen[kind].push(match);
        return `<${kind}:${seen[kind].indexOf(match) + 1}>`;
    };
    // The clock of the server may be another one
    const [from, to] = [recorder.started - 60_000, Date.now() + 60_000];
    const date = (match) => {
        if (match === serverDate(recorder.inOneWeek)) return "<in one week>";
        const time = Date.parse(match);
        return from <= time && time <= to ? "<date>" : match;
    };
    const origins = [...new Set([recorder.server.url, EXTERNAL_DOMAIN].filter(Boolean))].sort((a, b) => b.length - a.length);
    const text = (string) =>
        origins.reduce((value, origin) => value.replaceAll(origin, "<url>"), string)
            .replaceAll(`-${recorder.suffix}@`, "@")
            .replace(/eyJ[\w-]+\.[\w-]+\.[\w-]+/g, "<jwt>")
            .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g, numbered("uuid"))
            .replace(/\b(?:[0-9a-f]{64}|[0-9a-f]{20})\b/g, numbered("file"))
            .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{6}Z/g, date);
    const walk = (item, key) => {
        if (key === "gitHash") return "<gitHash>";
        // The id of a Send as it is in its link
        if (["accessId", "id"].includes(key) && /^[\w-]{22}$/.test(item)) return numbered("accessId")(item);
        // The salted hash of a Send's password, which its owner gets to see
        if (key === "password" && /^[\w-]{43}$/.test(item)) return "<hash>";
        // Counts down from a multiple of ten
        if (key === "expires_in") return Math.ceil(item / 10) * 10;
        if (typeof item === "string") return text(item);
        if (Array.isArray(item)) return item.map((i) => walk(i));
        if (item === null || typeof item !== "object") return item;
        return Object.fromEntries(Object.entries(item).map(([k, v]) => [k, walk(v, k)]));
    };
    return walk(value);
}

// Compares with expected/<name>.json, or writes it with `--test-update-snapshots`.
export function matchesExpected(t, name, value) {
    t.assert.fileSnapshot(value, join(import.meta.dirname, "expected", `${name}.json`));
}
