import assert from "node:assert/strict";
import { execFile, execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { parseEnv, promisify } from "node:util";
import { Recorder, Server, until } from "../standalone-baseline/lib.mjs";
import { Ledger } from "./ledger.mjs";
import { databaseEndpoint, pushStub, s3Stub, smtpStub } from "./stubs.mjs";

const exec = promisify(execFile);
const root = resolve(import.meta.dirname, "../..");
const playwright = join(root, "playwright");
const fixtureEnv = join(playwright, "test.env");
const { POSTGRES_USER, POSTGRES_DB, POSTGRES_PASSWORD } = parseEnv(readFileSync(fixtureEnv, "utf8"));

async function processStopped(pid) {
    if (process.platform === "linux") {
        const stat = await readFile(`/proc/${pid}/stat`, "utf8");
        // The parenthesized command name may itself contain spaces or parentheses.
        return stat[stat.lastIndexOf(")") + 2] === "T";
    }
    const { stdout } = await exec("ps", ["-o", "state=", "-p", String(pid)], { timeout: 500 });
    return stdout.includes("T");
}

// The daemon of the whole run. The Docker CLI reads the current context each time, so without this a `docker context use`
// meanwhile would send the cleanup to another daemon.
let dockerEnv;
function pinDocker() {
    const context = execFileSync("docker", ["context", "show"], { encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "inherit"] }).trim();
    dockerEnv = { ...process.env, DOCKER_CONTEXT: context };
    return context;
}

// A terminal interrupt goes to the foreground group; let Docker finish its current request before cleanup.
function dockerCommand(args, timeout, operation = args[0]) {
    return new Promise((resolve, reject) => {
        const child = spawn("docker", args, { detached: true, env: dockerEnv, stdio: ["ignore", "pipe", "pipe"] });
        const out = [];
        child.stdout.on("data", (chunk) => out.push(chunk));
        child.stderr.resume();
        const timer = setTimeout(() => {
            try {
                if (child.pid) process.kill(-child.pid, "SIGKILL");
            } catch (e) {
                if (e.code !== "ESRCH") reject(e);
            }
        }, timeout);
        child.once("error", reject);
        child.once("close", (code, signal) => {
            clearTimeout(timer);
            if (code === 0) resolve(Buffer.concat(out).toString().trim());
            else reject(Object.assign(new Error(`Docker ${operation} failed with ${signal ?? code}`), { killed: signal === "SIGKILL" }));
        });
    });
}

// Use the baseline's Postgres service and dynamic-port override, with a separate project and volume per run.
class Postgres {
    project = `vw-fault-${process.pid}-${randomBytes(4).toString("hex")}`;
    #paused = false;
    #endpoint;
    #controls = new Set();

    constructor(event) {
        this.event = event;
    }

    compose(args, timeout = 15_000) {
        return dockerCommand(["compose", "--project-name", this.project,
            "--project-directory", playwright, "--file", join(playwright, "docker-compose.yml"),
            "--file", join(root, "tools/standalone-baseline/compose.yml"), "--env-file", fixtureEnv,
            "--profile", "playwright", ...args], timeout, `compose ${args[0]}`);
    }

    async #control(fault, apply) {
        const pending = apply();
        this.#controls.add(pending);
        try {
            const details = await pending;
            this.event("postgres-fault", { fault, ...details });
            return details;
        } finally {
            this.#controls.delete(pending);
        }
    }

    async start() {
        this.#endpoint = await databaseEndpoint();
        this.event("postgres-compose-up");
        await this.#control("start", () => this.compose(["up", "--detach", "Postgres"], 120_000).then(() => ({})));
        await this.#connectEndpoint();
    }

    async #connectEndpoint() {
        const address = await this.compose(["port", "Postgres", "5432"]);
        assert.match(address, /^127\.0\.0\.1:\d+$/);
        this.#endpoint.forwardTo(Number(address.split(":")[1]));
        await this.ready();
    }

    url(replica) {
        const url = new URL(`postgresql://127.0.0.1:${this.#endpoint.port}/${encodeURIComponent(POSTGRES_DB)}`);
        url.username = POSTGRES_USER;
        url.password = POSTGRES_PASSWORD;
        url.search = new URLSearchParams({ application_name: `vw-${replica}`, connect_timeout: "2" });
        return url.toString();
    }

    async ready() {
        await until("PostgreSQL accepts TCP connections", async () => {
            try {
                await this.sql("SELECT 1");
                return true;
            } catch (e) {
                if (e.killed) throw e;
                return false;
            }
        }, 45_000);
    }

    sql(statement, { application = "observer", timeout = 8_000 } = {}) {
        return this.compose(["exec", "-T", "-e", `PGPASSWORD=${POSTGRES_PASSWORD}`, "-e", "PGCONNECT_TIMEOUT=2",
            "-e", `PGAPPNAME=${application}`, "-e", "PGOPTIONS=-c default_transaction_read_only=off",
            "Postgres", "psql", "-qXh", "127.0.0.1", "-U", POSTGRES_USER, "-d", POSTGRES_DB,
            "-At", "-v", "ON_ERROR_STOP=1", "-c", statement], timeout);
    }

    stop() {
        // Existing sessions remain connected until PostgreSQL stops. Refuse new sessions until it is back.
        this.#endpoint.forwardTo(undefined);
        return this.#control("stop", async () => {
            await this.compose(["stop", "--timeout", "5", "Postgres"]);
            return { exitCode: await this.#exitCode() };
        });
    }

    async #exitCode() {
        const container = await this.compose(["ps", "--all", "--quiet", "Postgres"]);
        const state = await dockerCommand(["inspect", "--format", "{{.State.Status}} {{.State.ExitCode}}", container], 8_000);
        assert.match(state, /^exited \d+$/);
        return Number(state.split(" ")[1]);
    }

    crash() {
        this.#endpoint.forwardTo(undefined);
        return this.#control("crash", async () => {
            await this.compose(["kill", "--signal", "SIGKILL", "Postgres"]);
            const exitCode = await this.#exitCode();
            assert.equal(exitCode, 137, "PostgreSQL exited after SIGKILL");
            return { exitCode, signal: "SIGKILL" };
        });
    }

    async restart() {
        // 'start' retains the container and volume after 'stop'.
        await this.#control("restart", async () => {
            await this.compose(["start", "Postgres"]);
            await this.#connectEndpoint();
            return { postmasterStarted: await this.sql("SELECT pg_postmaster_start_time()") };
        });
    }

    async pause() {
        await this.#control("pause", async () => {
            await this.compose(["pause", "Postgres"]);
            this.#paused = true;
        });
    }

    async resume() {
        await this.#control("resume", async () => {
            await this.compose(["unpause", "Postgres"]);
            this.#paused = false;
        });
    }

    async terminateSessions() {
        const severed = Number(await this.sql("SELECT count(*) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B') AND pg_terminate_backend(pid)"));
        this.event("postgres-fault", { fault: "terminate-sessions", severed });
        return severed;
    }

    async readOnly(enabled) {
        const database = '"' + POSTGRES_DB.replaceAll('"', '""') + '"';
        await this.sql(`ALTER DATABASE ${database} SET default_transaction_read_only = ${enabled ? "on" : "off"}`);
        await this.terminateSessions();
        this.event("postgres-fault", { fault: "read-only", enabled });
    }

    async close() {
        await Promise.allSettled(this.#controls);
        try {
            if (this.#paused) await this.resume();
        } finally {
            try {
                const project = `label=com.docker.compose.project=${this.project}`;
                await until(`Compose project ${this.project} has no resources`, async () => {
                    try {
                        await this.compose(["down", "--timeout", "5", "--volumes", "--remove-orphans"], 8_000);
                    } catch (error) {
                        this.event("postgres-cleanup-retry", { error: error.message });
                    }
                    const lists = await Promise.all([["ps", "-aq"], ["network", "ls", "-q"], ["volume", "ls", "-q"]].map((cmd) =>
                        dockerCommand([...cmd, "--filter", project], 5_000)));
                    return lists.every((result) => result === "");
                }, 15_000);
            } finally {
                await this.#endpoint?.close();
            }
        }
    }
}

async function tlsOptions(dir) {
    const ca = join(dir, "ca.pem");
    const caKey = join(dir, "ca.key");
    const cert = join(dir, "push.pem");
    const key = join(dir, "push.key");
    const csr = join(dir, "push.csr");
    const req = ["req", "-new", "-newkey", "rsa:2048", "-nodes"];
    // The generated root is used only by the two Linux server processes via SSL_CERT_FILE.
    const openssl = (args) => exec("openssl", args, { timeout: 10_000 });
    await openssl([...req, "-x509", "-days", "1", "-subj", "/CN=Vaultwarden fault test root", "-keyout", caKey, "-out", ca]);
    await openssl([...req, "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1", "-keyout", key, "-out", csr]);
    await openssl(["x509", "-req", "-in", csr, "-CA", ca, "-CAkey", caKey, "-CAcreateserial",
        "-copy_extensions", "copy", "-days", "1", "-out", cert]);
    return { ca, key: readFileSync(key), cert: readFileSync(cert) };
}

export class Lab {
    db = new Postgres((event, details) => this.event(event, details));
    #replicas = new Map();
    #env = new Map();
    #services = [];
    #closing;
    #starting;
    #blockedAttachment;
    #offered = new Map();
    #lastPid = new Map();

    constructor() {
        const evidenceParent = process.env.VW_FAULT_EVIDENCE_DIR;
        if (evidenceParent) mkdirSync(evidenceParent, { recursive: true });
        this.evidence = mkdtempSync(join(evidenceParent ? resolve(evidenceParent) : tmpdir(), "vw-fault-evidence-"));
        this.keepEvidence = Boolean(evidenceParent);
        this.dir = mkdtempSync(join(tmpdir(), "vw-fault-data-"));
        this.data = join(this.dir, "data");
        this.attachments = join(this.data, "attachments");
        // Where each replica sees the attachments and Sends folders
        this.files = { A: this.data, B: this.data };
        mkdirSync(this.data);
        this.dockerContext = pinDocker();
    }

    event(event, details = {}) {
        const row = { event, utc: new Date().toISOString(), elapsedMs: Math.round(performance.now()), ...details };
        appendFileSync(join(this.evidence, "timeline.ndjson"), JSON.stringify(row) + "\n", { mode: 0o600 });
    }

    ledger(name) {
        const ledger = new Ledger(join(this.evidence, `${name}.ndjson`));
        this.#offered.set(ledger, 0);
        return ledger;
    }

    seal(ledger) {
        ledger.seal(this.#offered.get(ledger));
    }

    start() {
        return this.#starting = this.#start();
    }

    async #start() {
        const storage = process.env.VW_FAULT_STORAGE ?? "local";
        assert.ok(["local", "s3"].includes(storage), "VW_FAULT_STORAGE must be local or s3");
        const upstream = storage === "s3" ? process.env.VW_FAULT_S3_UPSTREAM : undefined;
        this.event("start", { project: this.db.project, storage, realStore: Boolean(upstream), dockerContext: this.dockerContext, node: process.version });
        const tls = await tlsOptions(this.dir);
        this.smtp = await smtpStub();
        this.#services.push(this.smtp);
        this.push = await pushStub(tls);
        this.#services.push(this.push);
        if (storage === "s3") {
            // A real server in place of the stub, such as the one that real-store.sh starts. Each run has its own folder there.
            const folder = upstream && new URL(upstream);
            if (folder) folder.pathname = `${folder.pathname.replace(/\/$/, "")}/${this.db.project}`;
            this.s3 = await s3Stub(folder?.href);
            this.#services.push(this.s3);
            if (upstream) await this.s3.store.assertUnversioned();
        }
        await this.db.start();
        this.event("postgres-ready", { version: await this.db.sql("SHOW server_version") });
        const env = {
            DATA_FOLDER: this.data,
            SMTP_HOST: "127.0.0.1", SMTP_PORT: String(this.smtp.port), SMTP_SECURITY: "off",
            SMTP_FROM: "fault-sender@baseline.example", SMTP_TIMEOUT: "4", SIGNUPS_VERIFY: "false",
            PUSH_ENABLED: "true", PUSH_INSTALLATION_ID: "fixture-installation-id",
            PUSH_INSTALLATION_KEY: "fixture-installation-key", PUSH_RELAY_URI: this.push.origin + "/relay",
            PUSH_IDENTITY_URI: this.push.origin + "/identity", SSL_CERT_FILE: tls.ca,
            HTTP_REQUEST_BLOCK_NON_GLOBAL_IPS: "false", DISABLE_ICON_DOWNLOAD: "true",
            HTTP_PROXY: "http://127.0.0.1:9", HTTPS_PROXY: "http://127.0.0.1:9", NO_PROXY: "127.0.0.1",
            DATABASE_TIMEOUT: "2", DATABASE_MAX_CONNS: "4", ROCKET_WORKERS: "2",
            ...(this.s3 && { ATTACHMENTS_FOLDER: this.s3.folder("attachments"), SENDS_FOLDER: this.s3.folder("sends") }),
        };
        // A initializes the schema and shared RSA material before B starts.
        for (const replica of ["A", "B"]) {
            if (this.#closing) return;
            const tmp = join(this.dir, `tmp-${replica}`);
            mkdirSync(tmp);
            const settings = { ...env, TMP_FOLDER: tmp, DATABASE_URL: this.db.url(replica) };
            // The same storage as each replica mounts it, such as two NFS mounts of one export. See FIL-02.
            const mount = process.env[`VW_FAULT_FILES_${replica}`];
            if (mount && !this.s3) {
                const own = (folder) => join(resolve(mount), this.db.project, folder);
                Object.assign(settings, { ATTACHMENTS_FOLDER: own("attachments"), SENDS_FOLDER: own("sends") });
                this.files[replica] = own("");
                mkdirSync(this.files[replica], { recursive: true });
                this.mounted = true;
            }
            if (replica === "B") settings.DOMAIN = this.server("A").url;
            this.#env.set(replica, settings);
            let server;
            try {
                server = await Server.start(settings);
            } catch (error) {
                this.#captureLog(replica, error.message, "startup");
                throw new Error(`Replica ${replica} could not start; see retained server diagnostics`);
            }
            this.#replicas.set(replica, server);
            this.event("replica-ready", { replica, url: server.url, pid: server.pid });
        }
    }

    server(replica) {
        const server = this.#replicas.get(replica);
        assert.ok(server, `Unknown replica ${replica}`);
        return server;
    }

    // What a replica was started with
    settings(replica) {
        return this.#env.get(replica);
    }

    async call(replica, method, path, options, operation) {
        assert.ok(path.startsWith("/") && !path.startsWith("//"), "Replica calls require a relative API path");
        assert.ok(!this.#closing, "Lab is closing");
        const send = () => new Recorder(this.server(replica)).call(replica, method, path, options);
        if (method === "GET" || method === "HEAD" ||
            (method === "POST" && path === "/identity/accounts/register/send-verification-email")) return send();
        assert.ok(this.#offered.has(operation?.ledger), "Mutation requires a lab ledger");
        const { ledger, effect, witness } = operation;
        this.#offered.set(ledger, this.#offered.get(ledger) + 1);
        return ledger.attempt(replica, effect, send, witness);
    }

    async replicaFault(replica, fault, restartOverrides = {}) {
        const server = this.server(replica);
        const pid = server.pid;
        const previousPid = pid ?? this.#lastPid.get(replica);
        if (fault !== "restart") assert.ok(pid, `Replica ${replica} is already down`);
        let details;
        switch (fault) {
            case "stop":
            case "kill": {
                details = await server.terminate(fault === "kill" ? "SIGKILL" : "SIGTERM");
                assert.ok(details, `Replica ${replica} did not exit`);
                if (fault === "kill") assert.equal(details.signal, "SIGKILL");
                this.#lastPid.set(replica, pid);
                break;
            }
            case "pause":
            case "resume": {
                const paused = fault === "pause";
                server.signal(paused ? "SIGSTOP" : "SIGCONT");
                await until(`replica ${replica} is ${paused ? "stopped" : "resumed"}`, async () => {
                    assert.equal(server.pid, pid, `Replica ${replica} exited during ${fault}`);
                    return await processStopped(pid) === paused;
                }, 2_000);
                break;
            }
            case "restart":
                this.#captureLog(replica, server.log, previousPid);
                await server.restart({ ...this.#env.get(replica), ...restartOverrides });
                assert.ok(server.pid && server.pid !== previousPid, `Replica ${replica} did not restart`);
                details = { previousPid, newPid: server.pid };
                break;
            default: throw new Error(`Unknown replica fault ${fault}`);
        }
        this.event("replica-fault", { replica, fault, pid, ...details });
        return details;
    }

    serviceFault(service, mode) {
        const stub = { smtp: this.smtp, push: this.push, s3: this.s3 }[service];
        assert.ok(stub, `Unknown or disabled service ${service}`);
        stub.fault(mode);
        this.event("service-fault", { service, mode });
    }

    blockLocalAttachment(cipher) {
        assert.match(cipher, /^[\da-f-]{36}$/i);
        assert.equal(this.#blockedAttachment, undefined);
        mkdirSync(this.attachments, { recursive: true });
        const path = join(this.attachments, cipher);
        // A file in place of the per-cipher directory rejects writes even when running as root.
        writeFileSync(path, "", { flag: "wx" });
        this.#blockedAttachment = path;
        this.event("local-attachment-blocked", { cipher });
    }

    unblockLocalAttachment() {
        assert.ok(this.#blockedAttachment);
        rmSync(this.#blockedAttachment);
        this.#blockedAttachment = undefined;
        this.event("local-attachment-unblocked");
    }

    #captureLog(replica, log, pid) {
        // Retain only recognized diagnostics. Request paths, SQL, exception text and payloads can contain secrets.
        const lines = log.split("\n").flatMap((line) => {
            const match = line.match(/^\[([\d :.-]+)\]\[[\w: ]+\]\[(\w+)\] (.+)$/);
            if (!match) return [];
            const [, time, level, message] = match;
            const safe = [
                "Rocket has launched", "Purging sends", "Can't connect to database", "Error creating database pool",
                "Error acquiring connection", "Error retrieving connection from pool", "Timeout waiting for database connection",
                "Unauthorized Error: Error getting DB",
                "Received SIGTERM", "Received SIGINT",
            ].find((prefix) => message.startsWith(prefix));
            return safe ? [`${time} ${level} ${safe}`] : [];
        });
        writeFileSync(join(this.evidence, `server-${replica}-${pid ?? "unknown"}.log`), lines.join("\n") + "\n", { mode: 0o600 });
    }

    async close() {
        return this.#closing ??= this.#close();
    }

    async #close() {
        await this.#starting?.catch(() => {});
        const results = await Promise.allSettled([...this.#replicas].map(async ([replica, server]) => {
            const pid = server.pid ?? this.#lastPid.get(replica);
            try {
                await server.stop();
            } finally {
                this.#captureLog(replica, server.log, pid);
            }
        }));
        results.push(...await Promise.allSettled([this.db.close(), ...this.#services.map((service) => service.close())]));
        // Each on its own: a mount that fails doesn't keep the others from being removed.
        results.push(...await Promise.allSettled([...new Set([this.dir, this.files.A, this.files.B])].map(async (folder) =>
            rmSync(folder, { recursive: true, force: true, maxRetries: 3 }))));
        const errors = results.filter(({ status }) => status === "rejected").map(({ reason }) => reason);
        if (errors.length) throw new AggregateError(errors, "Fault lab cleanup failed");
    }
}
