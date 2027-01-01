import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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

// Use the baseline's Postgres service and dynamic-port override, with a separate project and volume per run.
class Postgres {
    project = `vw-fault-${process.pid}-${randomBytes(4).toString("hex")}`;
    #paused = false;
    #endpoint;

    async compose(args, timeout = 15_000) {
        const { stdout } = await exec("docker", ["compose", "--project-name", this.project,
            "--project-directory", playwright, "--file", join(playwright, "docker-compose.yml"),
            "--file", join(root, "tools/standalone-baseline/compose.yml"), "--env-file", fixtureEnv,
            "--profile", "playwright", ...args], { timeout });
        return stdout.trim();
    }

    async start() {
        this.#endpoint = await databaseEndpoint();
        await this.compose(["up", "--detach", "Postgres"], 120_000);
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
        return this.compose(["stop", "--timeout", "5", "Postgres"]);
    }

    async restart() {
        // 'start' retains the container and volume after 'stop'.
        await this.compose(["start", "Postgres"]);
        await this.#connectEndpoint();
    }

    async pause() {
        await this.compose(["pause", "Postgres"]);
        this.#paused = true;
    }

    async resume() {
        await this.compose(["unpause", "Postgres"]);
        this.#paused = false;
    }

    terminateSessions() {
        return this.sql("SELECT count(*) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B') AND pg_terminate_backend(pid)");
    }

    async readOnly(enabled) {
        const database = '"' + POSTGRES_DB.replaceAll('"', '""') + '"';
        await this.sql(`ALTER DATABASE ${database} SET default_transaction_read_only = ${enabled ? "on" : "off"}`);
        await this.terminateSessions();
    }

    async close() {
        try {
            if (this.#paused) await this.resume();
        } finally {
            try {
                await this.compose(["down", "--timeout", "5", "--volumes", "--remove-orphans"], 30_000);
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
    db = new Postgres();
    #replicas = new Map();
    #env = new Map();
    #services = [];
    #closing;
    #starting;
    #blockedAttachment;

    constructor() {
        const evidenceParent = process.env.VW_FAULT_EVIDENCE_DIR;
        if (evidenceParent) mkdirSync(evidenceParent, { recursive: true });
        this.evidence = mkdtempSync(join(evidenceParent ? resolve(evidenceParent) : tmpdir(), "vw-fault-evidence-"));
        this.keepEvidence = Boolean(evidenceParent);
        this.dir = mkdtempSync(join(tmpdir(), "vw-fault-data-"));
        this.data = join(this.dir, "data");
        this.attachments = join(this.data, "attachments");
        mkdirSync(this.data);
    }

    event(event, details = {}) {
        const row = { event, utc: new Date().toISOString(), elapsedMs: Math.round(performance.now()), ...details };
        appendFileSync(join(this.evidence, "timeline.ndjson"), JSON.stringify(row) + "\n", { mode: 0o600 });
    }

    ledger(name) {
        return new Ledger(join(this.evidence, `${name}.ndjson`));
    }

    start() {
        return this.#starting = this.#start();
    }

    async #start() {
        const storage = process.env.VW_FAULT_STORAGE ?? "local";
        assert.ok(["local", "s3"].includes(storage), "VW_FAULT_STORAGE must be local or s3");
        this.event("start", { project: this.db.project, storage, node: process.version });
        const tls = await tlsOptions(this.dir);
        this.smtp = await smtpStub();
        this.#services.push(this.smtp);
        this.push = await pushStub(tls);
        this.#services.push(this.push);
        if (storage === "s3") {
            this.s3 = await s3Stub();
            this.#services.push(this.s3);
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
            const tmp = join(this.dir, `tmp-${replica}`);
            mkdirSync(tmp);
            const settings = { ...env, TMP_FOLDER: tmp, DATABASE_URL: this.db.url(replica) };
            if (replica === "B") settings.DOMAIN = this.server("A").url;
            this.#env.set(replica, settings);
            const server = await Server.start(settings);
            this.#replicas.set(replica, server);
            this.event("replica-ready", { replica, url: server.url });
        }
    }

    server(replica) {
        const server = this.#replicas.get(replica);
        assert.ok(server, `Unknown replica ${replica}`);
        return server;
    }

    async call(replica, method, path, options) {
        assert.ok(path.startsWith("/") && !path.startsWith("//"), "Replica calls require a relative API path");
        return new Recorder(this.server(replica)).call(replica, method, path, options);
    }

    async replicaFault(replica, fault, restartOverrides = {}) {
        this.event("replica-fault", { replica, fault });
        const server = this.server(replica);
        switch (fault) {
            case "stop": return server.terminate();
            case "kill": return server.terminate("SIGKILL");
            case "pause": return server.signal("SIGSTOP");
            case "resume": return server.signal("SIGCONT");
            case "restart": return server.restart({ ...this.#env.get(replica), ...restartOverrides });
            default: throw new Error(`Unknown replica fault ${fault}`);
        }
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

    async close() {
        return this.#closing ??= this.#close();
    }

    async #close() {
        await this.#starting?.catch(() => {});
        const results = await Promise.allSettled([...this.#replicas.values()].map((server) => server.stop()));
        results.push(...await Promise.allSettled([this.db.close(), ...this.#services.map((service) => service.close())]));
        rmSync(this.dir, { recursive: true, force: true });
        if (!this.keepEvidence) rmSync(this.evidence, { recursive: true, force: true });
        const errors = results.filter(({ status }) => status === "rejected").map(({ reason }) => reason);
        if (errors.length) throw new AggregateError(errors, "Fault lab cleanup failed");
    }
}
