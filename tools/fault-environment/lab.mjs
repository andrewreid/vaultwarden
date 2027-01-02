import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";
import { createDatabase, selectRuntime, tcpReady, withReadinessLogs } from "../standalone-baseline/container-runtime.mjs";
import { databases, readSettings } from "../standalone-baseline/database-service.mjs";
import { Recorder, Server, until } from "../standalone-baseline/lib.mjs";
import { Ledger } from "./ledger.mjs";
import { WorkerLedger } from "./worker-ledger.mjs";
import { databaseEndpoint, pushStub, s3Stub, smtpStub } from "./stubs.mjs";

const exec = promisify(execFile);
const { POSTGRES_USER, POSTGRES_DB, POSTGRES_PASSWORD } = readSettings();

// The state letter in a Linux /proc/<pid>/stat line. The parenthesized command name may itself contain spaces or parentheses.
const procState = (stat) => stat[stat.lastIndexOf(")") + 2];

async function processStopped(pid) {
    if (process.platform === "linux") return procState(await readFile(`/proc/${pid}/stat`, "utf8")) === "T";
    const { stdout } = await exec("ps", ["-o", "state=", "-p", String(pid)], { timeout: 500 });
    return stdout.includes("T");
}

// Use the baseline's PostgreSQL service and loopback publication, with a separate database per run.
class Postgres {
    project = `vw-fault-${process.pid}-${randomBytes(4).toString("hex")}`;
    #paused = false;
    #heldBackend;
    // A shutdown or crash has begun and restart() has not completed.
    #down = false;
    #endpoint;
    #controls = new Set();
    #startup = new AbortController();

    constructor(event, pair = false) {
        this.backend = selectRuntime();
        console.error(`Container runtime: ${this.backend}`);
        this.runtime = createDatabase(this.backend, this.project, databases.postgresql,
            { fault: true, diagnostic: event, extraPorts: pair ? [5433] : [] });
        this.event = event;
    }

    async #control(fault, apply) {
        this.#startup.signal.throwIfAborted();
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
        this.#startup.signal.throwIfAborted();
        this.event(this.backend === "docker" ? "postgres-compose-up" : "postgres-startup");
        await this.#control("start", () => this.runtime.start(this.#startup.signal).then(() => ({})));
        await this.#connectEndpoint();
    }

    beginClose() {
        this.#startup.abort();
    }

    async #connectEndpoint() {
        const address = await this.runtime.address();
        assert.match(address, /^127\.0\.0\.1:\d+$/);
        this.#endpoint.forwardTo(Number(address.split(":")[1]));
        await withReadinessLogs(() => this.ready(), this.runtime.logs, this.#startup.signal);
    }

    url(replica, database = POSTGRES_DB) {
        const url = new URL(`postgresql://127.0.0.1:${this.#endpoint.port}/${encodeURIComponent(database)}`);
        url.username = POSTGRES_USER;
        url.password = POSTGRES_PASSWORD;
        url.search = new URLSearchParams({ application_name: `vw-${replica}`, connect_timeout: "2" });
        return url.toString();
    }

    answersNewConnection() {
        return tcpReady(this.#endpoint.port, true);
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

    sql(statement, { application = "observer", timeout = 8_000, database = POSTGRES_DB, port = this.writerPort ?? 5432 } = {}) {
        return this.runtime.exec(["-e", `PGPASSWORD=${POSTGRES_PASSWORD}`, "-e", "PGCONNECT_TIMEOUT=2",
            "-e", `PGAPPNAME=${application}`, "-e", "PGOPTIONS=-c default_transaction_read_only=off"],
            ["psql", "-qXh", "127.0.0.1", "-p", String(port), "-U", POSTGRES_USER, "-d", database,
            "-At", "-v", "ON_ERROR_STOP=1", "-c", statement], timeout);
    }

    // DB-07: the endpoint changes only new sessions. Existing sessions deliberately stay on their server until fenced.
    async routeWriter(port) {
        assert.ok([5432, 5433].includes(port));
        const address = await this.runtime.addressFor(port);
        assert.match(address, /^127\.0\.0\.1:\d+$/);
        this.#endpoint.forwardTo(Number(address.split(":")[1]));
        this.writerPort = port;
        this.event("writer-endpoint", { port });
    }

    // The caller must stop the replicas so PostgreSQL can copy the fixture database.
    async cloneDatabase(name) {
        assert.match(name, /^[a-z][a-z0-9_]*$/);
        const source = '"' + POSTGRES_DB.replaceAll('"', '""') + '"';
        await this.sql(`CREATE DATABASE "${name}" TEMPLATE ${source}`, { database: "postgres" });
    }

    stop() {
        this.#down = true;
        // Existing sessions remain connected until PostgreSQL stops. Refuse new sessions until it is back.
        this.#endpoint.forwardTo(undefined);
        return this.#control("stop", async () => {
            await this.runtime.stop();
            const exitCode = await this.runtime.exitCode();
            assert.equal(exitCode, 0, "PostgreSQL stopped gracefully");
            return { exitCode };
        });
    }

    crash() {
        this.#down = true;
        this.#endpoint.forwardTo(undefined);
        return this.#control("crash", async () => {
            await this.runtime.kill();
            const exitCode = await this.runtime.exitCode();
            assert.equal(exitCode, 137, "PostgreSQL exited after SIGKILL");
            return { exitCode, signal: "SIGKILL" };
        });
    }

    async restart() {
        // 'start' retains the container and volume after 'stop'.
        await this.#control("restart", async () => {
            await this.runtime.restart();
            await this.#connectEndpoint();
            this.#down = false;
            return { postmasterStarted: await this.sql("SELECT pg_postmaster_start_time()") };
        });
    }

    async #setPaused(paused) {
        // Cleanup must resume a partially applied freeze even if the runtime reports an error.
        if (paused) {
            this.#paused = true;
            await this.runtime.pause();
        } else {
            await this.runtime.resume();
            this.#paused = false;
        }
    }

    pause() {
        return this.#control("pause", () => this.#setPaused(true));
    }

    resume() {
        return this.#control("resume", () => this.#setPaused(false));
    }

    // The state letter of a server process in the container, or undefined once it is gone.
    async #backendState(pid) {
        assert.ok(Number.isSafeInteger(pid) && pid > 1);
        const stat = await this.runtime.exec([], ["sh", "-c", `cat /proc/${pid}/stat 2>/dev/null || true`], 8_000);
        return stat ? procState(stat) : undefined;
    }

    // Stops one backend, which then keeps its locks, through a shutdown too. Returns once the process is stopped.
    holdBackend(pid) {
        assert.equal(this.#heldBackend, undefined);
        return this.#control("hold-backend", async () => {
            this.#heldBackend = pid;
            await this.runtime.exec([], ["sh", "-c", `kill -STOP ${pid}`], 8_000);
            await until(`backend ${pid} is stopped`, async () => await this.#backendState(pid) === "T", 5_000);
            return { pid };
        });
    }

    releaseBackend() {
        const pid = this.#heldBackend;
        assert.ok(pid, "No backend is held");
        return this.#control("release-backend", async () => {
            await this.runtime.exec([], ["sh", "-c", `kill -CONT ${pid}`], 8_000);
            this.#heldBackend = undefined;
            return { pid };
        });
    }

    // A backend that has exited, reaped or not, holds no lock and runs no statement. This works during a shutdown,
    // when PostgreSQL no longer accepts a session that could ask.
    backendsExited(pids) {
        return this.#control("backends-exited", async () => {
            await until(`backends ${pids.join(", ")} have exited`, async () => (await Promise.all(pids.map((pid) =>
                this.#backendState(pid)))).every((state) => [undefined, "Z", "X"].includes(state)), 5_000);
            return { pids };
        });
    }

    // The first half of stop(): the same fast shutdown signal, sent from inside. The container still accepts commands
    // while backends remain, which Apple container refuses once its own stop has begun. Finish with stop().
    beginStop() {
        this.#down = true;
        this.#endpoint.forwardTo(undefined);
        return this.#control("begin-stop", async () => {
            await this.runtime.exec([], ["sh", "-c", 'kill -INT "$(head -n 1 "$PGDATA/postmaster.pid")"'], 8_000);
            return {};
        });
    }

    // After a drill that failed part way: no stopped backend, and PostgreSQL running.
    async recover() {
        if (this.#heldBackend) {
            // A container that is already gone took the process with it.
            await this.releaseBackend().catch((error) => { if (!this.#down) throw error; });
            this.#heldBackend = undefined;
        }
        if (this.#down) {
            // The shutdown may already be complete. Wait for the exit, whatever its code, before the next start.
            await this.#control("stop", async () => {
                await this.runtime.stop();
                return { exitCode: await this.runtime.exitCode() };
            });
            await this.restart();
        }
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
            if (this.#paused) {
                await this.#setPaused(false);
                this.event("postgres-fault", { fault: "resume" });
            }
        } finally {
            try {
                await this.runtime.close();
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
    db;
    pushEnabled = process.platform === "linux";
    #replicas = new Map();
    #replicaSettings;
    #replicaControls = new Set();
    #env = new Map();
    #services = [];
    #closing;
    #starting;
    #blockedAttachment;
    #offered = new Map();
    #lastPid = new Map();

    constructor(replicaSettings = {}, { postgresPair = false } = {}) {
        this.db = new Postgres((event, details) => this.event(event, details), postgresPair);
        this.postgresPair = postgresPair;
        this.#replicaSettings = replicaSettings;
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
    }

    event(event, details = {}) {
        const row = { event, utc: new Date().toISOString(), elapsedMs: Math.round(performance.now()), ...details };
        appendFileSync(join(this.evidence, "timeline.ndjson"), JSON.stringify(row) + "\n", { mode: 0o600 });
    }

    ledger(name, {worker=false} = {}) {
        const ledger = new (worker?WorkerLedger:Ledger)(join(this.evidence, `${name}.ndjson`));
        this.#offered.set(ledger, 0);
        return ledger;
    }

    seal(ledger) {
        return ledger.seal(this.#offered.get(ledger));
    }

    // An explicit, ledgered operator mutation in a drill (for example a synthetic revocation).
    control(ledger, replica, effect, send) {
        assert.ok(this.#offered.has(ledger), "Control requires a lab ledger");
        this.#offered.set(ledger, this.#offered.get(ledger) + 1);
        return ledger.attempt(replica, effect, send);
    }

    start() {
        return this.#starting = this.#start();
    }

    async #start() {
        const storage = process.env.VW_FAULT_STORAGE ?? "local";
        assert.ok(["local", "s3"].includes(storage), "VW_FAULT_STORAGE must be local or s3");
        const upstream = storage === "s3" ? process.env.VW_FAULT_S3_UPSTREAM : undefined;
        this.event("start", { project: this.db.project, storage, realStore: Boolean(upstream),
            dockerContext: this.db.runtime.dockerContext, node: process.version });
        if (this.pushEnabled) {
            const tls = await tlsOptions(this.dir);
            this.push = await pushStub(tls);
            this.#services.push(this.push);
            this.pushCA = tls.ca;
        }
        this.smtp = await smtpStub();
        this.#services.push(this.smtp);
        if (storage === "s3") {
            // A real server in place of the stub, such as the one that real-store.sh starts. Each run has its own folder there.
            const folder = upstream && new URL(upstream);
            if (folder) folder.pathname = `${folder.pathname.replace(/\/$/, "")}/${this.db.project}`;
            this.s3 = await s3Stub(folder?.href);
            this.#services.push(this.s3);
            if (upstream) await this.s3.store.assertUnversioned();
        }
        if (this.#closing) return;
        await this.db.start();
        if (this.postgresPair) {
            const { PostgresProxy } = await import("../standalone-baseline/pg-proxy.mjs");
            this.proxies = {};
            for (const replica of ["A", "B"]) {
                const proxy = await PostgresProxy.start(this.db.url(replica));
                this.proxies[replica] = proxy;
                this.#services.push({ close: () => proxy.stop() });
            }
        }
        this.event("postgres-ready", { version: await this.db.sql("SHOW server_version") });
        const env = {
            DATA_FOLDER: this.data,
            SMTP_HOST: "127.0.0.1", SMTP_PORT: String(this.smtp.port), SMTP_SECURITY: "off",
            SMTP_FROM: "fault-sender@baseline.example", SMTP_TIMEOUT: "4", SIGNUPS_VERIFY: "false",
            PUSH_ENABLED: String(this.pushEnabled),
            ...(this.push && {
                PUSH_INSTALLATION_ID: "fixture-installation-id",
                PUSH_INSTALLATION_KEY: "fixture-installation-key", PUSH_RELAY_URI: this.push.origin + "/relay",
                PUSH_IDENTITY_URI: this.push.origin + "/identity", SSL_CERT_FILE: this.pushCA,
            }),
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
            const settings = { ...env, TMP_FOLDER: tmp,
                DATABASE_URL: this.proxies?.[replica]?.url ?? this.db.url(replica), ...this.#replicaSettings };
            // The same storage as each replica mounts it, such as two NFS mounts of one export. See FIL-02.
            const mount = process.env[`VW_FAULT_FILES_${replica}`];
            if (mount && !this.s3) {
                const own = (folder) => join(resolve(mount), this.db.project, folder);
                Object.assign(settings, { ATTACHMENTS_FOLDER: own("attachments"), SENDS_FOLDER: own("sends") });
                this.files[replica] = own("");
                mkdirSync(this.files[replica], { recursive: true });
                this.mounted = true;
            }
            if (replica === "B") settings.DOMAIN ??= this.server("A").url;
            this.#env.set(replica, settings);
            let server;
            try {
                server = await Server.start(settings);
            } catch (error) {
                this.#captureLog(replica, error.message, "startup");
                const locations = error.message.match(/src\/[\w/.-]+\.rs:\d+/g) ?? [];
                throw new Error(`Replica ${replica} could not start; see retained server diagnostics${locations.length ? ` (${[...new Set(locations)].join(", ")})` : ""}`);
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
        assert.ok(!this.#closing, "Lab is closing");
        const pending = this.#replicaFault(replica, fault, restartOverrides);
        this.#replicaControls.add(pending);
        try {
            return await pending;
        } finally {
            this.#replicaControls.delete(pending);
        }
    }

    async #replicaFault(replica, fault, restartOverrides) {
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
            if (/^BUS05 capacity (?:checkout_failure=[a-z-]+|checkout_us=\d+ semaphore_us=\d+)$/.test(line)) return [line];
            const match = line.match(/^\[([\d :.-]+)\]\[[\w: ]+\]\[(\w+)\] (.+)$/);
            if (!match) return [];
            const [, time, level, message] = match;
            const safe = [
                "Rocket has launched", "Purging sends", "Can't connect to database", "Error creating database pool",
                "Error acquiring connection", "Error retrieving connection from pool", "Timeout waiting for database connection",
                "Unauthorized Error: Error getting DB",
                "Received SIGTERM", "Received SIGINT",
                "PostgreSQL notification subscription lost", "PostgreSQL notification subscription restored",
                "PostgreSQL notification revision reconciliation unavailable",
            ].find((prefix) => message.startsWith(prefix));
            return safe ? [`${time} ${level} ${safe}`] : [];
        });
        writeFileSync(join(this.evidence, `server-${replica}-${pid ?? "unknown"}.log`), lines.join("\n") + "\n", { mode: 0o600 });
    }

    async close() {
        return this.#closing ??= this.#close();
    }

    async #close() {
        this.db.beginClose();
        await this.#starting?.catch(() => {});
        await Promise.allSettled(this.#replicaControls);
        const results = await Promise.allSettled([...this.#replicas].map(async ([replica, server]) => {
            const pid = server.pid ?? this.#lastPid.get(replica);
            try {
                await server.stop();
            } finally {
                this.#captureLog(replica, server.log, pid);
            }
        }));
        results.push(...await Promise.allSettled([this.db.close(), ...this.#services.map((service) => service.close())]));
        results.push(...await Promise.allSettled([...this.#offered.keys()].map((ledger)=>ledger.close?.())));
        // Each on its own: a mount that fails doesn't keep the others from being removed.
        results.push(...await Promise.allSettled([...new Set([this.dir, this.files.A, this.files.B])].map(async (folder) =>
            rmSync(folder, { recursive: true, force: true, maxRetries: 3 }))));
        const errors = results.filter(({ status }) => status === "rejected").map(({ reason }) => reason);
        if (errors.length) throw new AggregateError(errors, "Fault lab cleanup failed");
    }
}
