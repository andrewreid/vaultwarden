// Managed servers that share a PostgreSQL database: two that start at once, and those that must not start at all.
// See docs/ha/CFG-05-provider-selection.md. What needs no database is in tests/managed_startup.rs.
//
// Every server gets to its database through a proxy of its own, which records what the server asks there.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash, generateKeyPairSync, randomBytes } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";

import { adminDiagnostics, standaloneDiagnosticsKeys } from "../standalone-baseline/admin-diagnostics.mjs";
import { Recorder, Server, boundedFetch, encrypted, signUp, until } from "../standalone-baseline/lib.mjs";
import { PostgresProxy } from "../standalone-baseline/pg-proxy.mjs";
import { Lab } from "./lab.mjs";
import { WriterPair } from "./writer-pair.mjs";

const DEPLOYMENT = "fault-lab";
const ROLE = "cfg05_role";
const secret = (name) => `${name}-${randomBytes(12).toString("hex")}`;
const DATABASE_PASSWORD = secret("database");
const SMTP_PASSWORD = secret("smtp");
const PUSH_KEY = secret("push");
const WAITING = "Another server is migrating the database, waiting until it is done";
const READ_ONLY = "The database isn't the writer, waiting until it is";
const LAUNCHED = "Rocket has launched";
const DIGEST = /^sha256:[0-9a-f]{64}$/;

const folder = join(import.meta.dirname, "../../migrations/postgresql");
const migrations = readdirSync(folder).sort().map((name) => ({
    version: name.split("_")[0].replaceAll("-", ""),
    sql: readFileSync(join(folder, name, "up.sql"), "utf8"),
}));
const versions = migrations.map(({ version }) => version);
const sha256 = (bytes) => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
// The same digest but for its last digit
const otherEnd = (digest) => digest.slice(0, -1) + (digest.endsWith("0") ? "1" : "0");
const pem = () => generateKeyPairSync("rsa", { modulusLength: 2048 }).privateKey.export({ type: "pkcs8", format: "pem" });

describe("CFG-05 managed startup", { timeout: 420_000 }, () => {
    const lab = new Lab({}, { postgresPair: true });
    const root = mkdtempSync(join(tmpdir(), "vw-cfg05-"));
    const key = pem();
    // All that any server wrote, to look for what must not be in there
    const servers = [];
    let databases = 0;

    before(async () => {
        await lab.db.start();
        await lab.db.sql(`CREATE ROLE ${ROLE} LOGIN PASSWORD '${DATABASE_PASSWORD}'`);
        mkdirSync(join(root, "shared"));
        writeFileSync(join(root, "shared/key.pem"), key, { mode: 0o600 });
    });

    after(async () => {
        try {
            const visible = servers.map(({ log }) => log).join("\n");
            const keyText = key.split("\n")[1];
            for (const [name, hidden] of Object.entries({
                DATABASE_PASSWORD, SMTP_PASSWORD, PUSH_KEY, ROLE, keyText, scheme: "postgresql://", other: "postgres://",
                parameter: "gssencmode",
            })) assert.ok(!visible.includes(hidden), `${name} is in the output of a server`);
        } finally {
            await Promise.allSettled(servers.map((server) => server.stop()));
            await lab.close();
            rmSync(root, { recursive: true, force: true });
            if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        }
    });

    // A database that isn't owned by the role of the servers, with the first `count` migrations
    async function createDatabase({ deployment = DEPLOYMENT, count = 0 } = {}) {
        const name = `managed_${++databases}`;
        const sql = (statement) => lab.db.sql(statement, { database: name, timeout: 30_000 });
        await lab.db.sql(`CREATE DATABASE ${name}`);
        await sql("REVOKE CONNECT ON DATABASE " + name + " FROM PUBLIC; " +
            `GRANT CONNECT ON DATABASE ${name} TO ${ROLE}; GRANT USAGE, CREATE ON SCHEMA public TO ${ROLE}`);
        if (deployment) await sql(`COMMENT ON DATABASE ${name} IS 'vaultwarden deployment ${deployment}'`);
        if (count) {
            await sql(`SET ROLE ${ROLE}; CREATE TABLE __diesel_schema_migrations (version VARCHAR(50) PRIMARY KEY NOT NULL, ` +
                "run_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP);" + migrations.slice(0, count).map(({ version, sql }) =>
                `${sql};\nINSERT INTO __diesel_schema_migrations (version) VALUES ('${version}');`).join("\n"));
        }
        const url = new URL(lab.db.url("managed", name));
        url.username = ROLE;
        url.password = DATABASE_PASSWORD;
        return { name, sql, url: url.href };
    }

    const appliedVersions = async ({ sql }) =>
        (await sql("SELECT version FROM __diesel_schema_migrations ORDER BY xmin::text::bigint")).split("\n");
    const isEmpty = async ({ sql }) => await sql("SELECT count(*) FROM pg_class JOIN pg_namespace n ON n.oid = relnamespace " +
        "WHERE nspname !~ '^(pg_|information_schema)'") === "0";

    // Stores a release, and returns what a server needs to use it.
    function deploy(policy = {}, header = {}) {
        const bytes = JSON.stringify({
            $release: {
                format: 1,
                deployment: DEPLOYMENT,
                profile: "standalone",
                providers: { config: "json", bus: "local", jobs: "local", availability: "standalone" },
                contracts: { config: 1, database: 1, bus: 1, jobs: 1, auth_state: 1, availability: 1 },
                signing_key: sha256(key),
                ...header,
            },
            domain: "http://localhost",
            icon_cache_folder: join(root, "shared/icons"),
            attachments_folder: join(root, "shared/attachments"),
            sends_folder: join(root, "shared/sends"),
            templates_folder: join(root, "shared/templates"),
            rsa_key_filename: join(root, "shared/key"),
            web_vault_enabled: false,
            disable_admin_token: true,
            login_ratelimit_max_burst: 1000,
            unauthenticated_ratelimit_max_burst: 1000,
            smtp_host: "127.0.0.1", smtp_port: 9, smtp_from: "fixture@fixture.example", smtp_security: "off",
            smtp_username: "fixture", smtp_password: SMTP_PASSWORD,
            push_installation_id: "fixture", push_installation_key: PUSH_KEY,
            ...policy,
        });
        const path = join(root, `release-${randomBytes(4).toString("hex")}.json`);
        writeFileSync(path, bytes, { mode: 0o600 });
        return { CONFIG_FILE: path, VW_HA_POLICY_REVISION: sha256(bytes) };
    }

    // The proxy of a server, and a start through it. `start` resolves once the server serves, and rejects once it exits.
    async function replica(t, database, site, env = {}) {
        const proxy = await PostgresProxy.start(database.url);
        t.after(() => proxy.stop());
        let server;
        const start = () => Server.start({
            // What lib.mjs sets for a standalone server is policy here
            WEB_VAULT_ENABLED: undefined, DISABLE_ADMIN_TOKEN: undefined, LOGIN_RATELIMIT_MAX_BURST: undefined,
            UNAUTHENTICATED_RATELIMIT_MAX_BURST: undefined, LOG_LEVEL: undefined, DOMAIN: undefined,
            VW_HA_CONFIG_MODE: "managed", VW_HA_DEPLOYMENT_ID: DEPLOYMENT, VW_HA_SITE_ID: site,
            DATABASE_URL: proxy.url, DB_CONNECTION_RETRIES: "3", DATABASE_TIMEOUT: "10",
            DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "4",
            ...env,
        }, (created) => {
            server = created;
            servers.push(created);
            t.after(() => created.stop());
        });
        return { proxy, start, get server() { return server; } };
    }

    // Without those that the driver sends for each new connection
    const statementsOf = (trips) =>
        trips.filter(({ kind, sql }) => kind === "execute" && !sql.startsWith("SET ")).map(({ sql }) => sql);

    const announced = ({ log }) => {
        const match = log.match(/Managed release (\S+) active: deployment (\S+), site (\S+), policy (\S+), set locally: (.+)/);
        assert.ok(match, "the server says what it runs with");
        const [, revision, deployment, site, policy, local] = match;
        // Before it does anything for somebody else
        assert.ok(match.index < log.indexOf(LAUNCHED));
        assert.match(policy, DIGEST);
        return { revision, deployment, site, policy, local: local.split(", ") };
    };

    async function assertSameService(a, b) {
        const [configA, configB] = await Promise.all([a, b].map(async ({ url }) => (await fetch(`${url}/api/config`)).json()));
        assert.deepEqual(configA, configB);
        // Each takes what the other signed and stored
        const device = await signUp(new Recorder(a), `cfg05-${randomBytes(4).toString("hex")}`);
        const item = { type: 2, name: encrypted("item"), secureNote: { type: 0 } };
        const { id } = await device.ok("POST", "/api/ciphers", item);
        const answer = await new Recorder(b).call("sync", "GET", "/api/sync", { token: device.token });
        assert.equal(answer.status, 200);
        assert.deepEqual(answer.body.ciphers.map((cipher) => cipher.id), [id]);
    }

    for (const count of [0, 40]) {
        test(`two servers start at once on a database with ${count} migrations`, async (t) => {
            const database = await createDatabase({ count });
            const release = deploy();
            const a = await replica(t, database, "site-a", release);
            const b = await replica(t, database, "site-b", { ...release, DATABASE_MAX_CONNS: "3", DNS_PREFER_IPV6: "true" });
            let started;
            const [tripsA, tripsB] = await Promise.all([a, b].map(({ proxy, start }, i) =>
                proxy.record(() => i ? start() : (started = start()), { connections: true })));
            await started;

            assert.deepEqual(await appliedVersions(database), versions);
            // Together they ran each migration once
            const ran = [...tripsA, ...tripsB].filter(({ kind, sql }) => kind === "execute" && migrations.some((m) => m.sql === sql));
            assert.equal(ran.length, migrations.length - count);
            const [siteA, siteB] = [a, b].map(({ server }) => announced(server));
            assert.equal(siteA.policy, siteB.policy);
            assert.equal(siteA.revision, release.VW_HA_POLICY_REVISION);
            assert.deepEqual([siteA.site, siteB.site, siteA.deployment], ["site-a", "site-b", DEPLOYMENT]);
            assert.deepEqual(siteA.local.sort(), ["database_max_conns", "database_min_conns"]);
            assert.deepEqual(siteB.local.sort(), ["database_max_conns", "database_min_conns", "dns_prefer_ipv6"]);
            await assertSameService(a.server, b.server);

            for (const trips of [tripsA, tripsB]) {
                // The connections of the admission, of which one that found the lock taken only tried it once
                const admission = [...new Set(trips.filter(({ sql }) => sql?.includes("pg_try_advisory_xact_lock"))
                    .map(({ connection }) => connection))];
                let steps = 0;
                for (const number of admission) {
                    const own = statementsOf(trips.filter(({ connection }) => connection === number));
                    assert.match(own[0], /shobj_description/);
                    // Again in each step, with the lock
                    const taken = own.filter((sql) => sql === "COMMIT").length;
                    const checks = own.filter((sql) => /shobj_description/.test(sql)).length;
                    assert.equal(checks, 1 + taken);
                    steps += taken;
                    const end = trips.findIndex(({ kind, connection }) => kind === "disconnect" && connection === number);
                    const next = trips.findIndex(({ kind, connection }) => kind === "connect" && connection === number + 1);
                    assert.ok(end >= 0 && next > end, "one connection at a time until the server is admitted");
                }
                assert.ok(steps > 0);
            }
        });
    }

    test("a server waits for the migrations of another, and says so at once", async (t) => {
        const database = await createDatabase({ count: 40 });
        const release = deploy();
        const a = await replica(t, database, "site-a", release);
        const b = await replica(t, database, "site-b", release);
        const migration = migrations[40].sql;
        const held = a.proxy.interrupt("hold", { test: (sql) => sql === migration });
        const startedA = a.start();
        await held.held;
        const startedB = b.start();
        await until("the other server waits", () => b.server?.log.includes(WAITING), 10_000);
        assert.deepEqual(await appliedVersions(database), versions.slice(0, 40));
        for (const { server } of [a, b]) assert.ok(!server.log.includes("Managed release") && !server.log.includes(LAUNCHED));
        a.proxy.clear();
        await Promise.all([startedA, startedB]);
        assert.deepEqual(await appliedVersions(database), versions);
        assert.ok(!a.server.log.includes(WAITING));
    });

    test("managed admin requires a session and renders release diagnostics without secrets", async (t) => {
        const database = await createDatabase();
        const paths = Object.fromEntries([
            "data_folder", "tmp_folder", "icon_cache_folder", "attachments_folder", "sends_folder",
            "templates_folder", "rsa_key_filename",
        ].map((name) => [name, secret(name) + "+canary"]));
        const credentials = {
            admin_token: secret("admin") + "+canary",
            hibp_api_key: secret("hibp") + "+canary",
            push_installation_id: secret("push-id") + "+canary",
            push_installation_key: PUSH_KEY,
            sso_client_secret: secret("sso") + "+canary",
            yubico_secret_key: secret("yubico") + "+canary",
            duo_skey: secret("duo") + "+canary",
            smtp_password: SMTP_PASSWORD,
        };
        const { data_folder, tmp_folder, ...sharedPaths } = paths;
        const shared = Object.fromEntries(Object.entries(sharedPaths).map(([name, path]) => [name, join(root, path)]));
        mkdirSync(join(root, data_folder));
        writeFileSync(`${shared.rsa_key_filename}.pem`, key, { mode: 0o600 });
        const release = deploy({
            ...shared,
            ...credentials,
            disable_admin_token: false,
            _enable_duo: false,
            _enable_smtp: false,
            _enable_yubico: false,
            http_request_block_regex: "github\\.com",
        });
        const a = await replica(t, database, "admin-site", {
            ...release, DATA_FOLDER: join(root, data_folder), TMP_FOLDER: join(root, tmp_folder),
        });
        const server = await a.start();
        const { policy: fingerprint } = announced(server);
        const revision = release.VW_HA_POLICY_REVISION;
        const post = (path, cookie) => boundedFetch(`${server.url}${path}`, {
            method: "POST",
            headers: { "content-type": "application/json", ...(cookie && { cookie }) },
            body: "{}",
        });
        for (const path of ["/admin/config", "/admin/config/delete"]) {
            const response = await post(path);
            assert.equal(response.status, 401, path);
            assert.ok(!(await response.text()).includes(revision), path);
        }
        const login = await boundedFetch(`${server.url}/admin`, {
            method: "POST",
            body: new URLSearchParams({ token: credentials.admin_token }),
            redirect: "manual",
        });
        assert.equal(login.status, 200);
        const cookie = login.headers.getSetCookie()[0]?.split(";")[0];
        assert.ok(cookie, "admin login issues a session");
        for (const path of ["/admin/config", "/admin/config/delete"]) {
            assert.equal((await post(path, cookie)).status, 409, path);
        }
        const get = async (path) => {
            const response = await boundedFetch(`${server.url}${path}`, { headers: { cookie } });
            assert.equal(response.status, 200, path);
            return response.text();
        };
        const settings = await get("/admin");
        assert.match(settings, /id="managed-config"/);
        assert.doesNotMatch(settings, /admin_settings\.js|id="config-form"/);

        const page = await get("/admin/diagnostics");
        const canaries = { ...paths, ...credentials, database_url: DATABASE_PASSWORD };
        for (const [field, value] of Object.entries(canaries)) {
            const values = [value];
            if (field in paths) values.push(join(root, value));
            if (field === "database_url") values.push(a.proxy.url);
            for (const original of values) {
                const bytes = Buffer.from(original);
                for (const encoded of [original, encodeURIComponent(original), bytes.toString("base64"), bytes.toString("base64url")]) {
                    assert.ok(!page.includes(encoded), `${field} appears in the diagnostics page`);
                    assert.ok(!settings.includes(encoded), `${field} appears in the settings page`);
                }
            }
        }

        const diagnostics = adminDiagnostics(page);
        assert.deepEqual(Object.keys(diagnostics).sort(), [...standaloneDiagnosticsKeys, "ha"].sort());
        assert.deepEqual({ ...diagnostics.ha, local_settings: diagnostics.ha.local_settings.toSorted() }, {
            mode: "managed",
            profile: "standalone",
            deployment_id: DEPLOYMENT,
            site_id: "admin-site",
            intended_revision: revision,
            applied_revision: revision,
            policy_fingerprint: fingerprint,
            local_settings: ["database_max_conns", "database_min_conns", "tmp_folder"],
            file_storage: { attachments: "verified", sends: "verified" },
            providers: { config: "json", bus: "local", jobs: "local", availability: "standalone" },
        });
        assert.match(page, /<h3>Managed configuration<\/h3>/);
        for (const [label, value] of [
            ["Release pinned for this process", revision],
            ["Release loaded by this process", revision],
            ["Policy fingerprint", fingerprint],
        ]) {
            assert.match(page, new RegExp(`<dt class="col-sm-5">${label}</dt>\\s*<dd class="col-sm-7"><code class="text-break">${value}</code></dd>`));
        }
    });

    test("the fingerprint is that of the shared policy", async (t) => {
        const database = await createDatabase();
        const start = async (policy, env) => {
            const { start } = await replica(t, database, "site-a", { ...deploy(policy), ...env });
            const server = await start();
            const { policy: fingerprint } = announced(server);
            await server.stop();
            return fingerprint;
        };
        const fingerprint = await start({});
        assert.equal(await start({ dns_prefer_ipv6: true }, { JOB_POLL_INTERVAL_MS: "0" }), fingerprint);
        assert.equal(await start({ smtp_password: `${SMTP_PASSWORD}-2` }), fingerprint);
        assert.notEqual(await start({ signups_allowed: false }), fingerprint);
    });

    // Starts a server that has to exit with `code` and `reason`, and returns what it asked its database.
    async function refused(t, database, env, code, reason) {
        const own = await replica(t, database, "site-b", env);
        const trips = await own.proxy.record(() => assert.rejects(own.start(), /The server exited/), { connections: true });
        const { log, exitCode } = own.server;
        assert.ok(log.includes(`Error loading config:\n  ${reason}\n\n`), `${reason}: ${log}`);
        assert.equal(exitCode, code, reason);
        for (const text of [LAUNCHED, "Managed release", "Job scheduler"]) assert.ok(!log.includes(text), text);
        return trips;
    }

    test("a server that isn't for this database changes nothing there", async (t) => {
        const release = deploy();
        for (const [deployment, reason] of [
            [null, "deployment: the database has no deployment identity. If it is the right one, its owner can set it with\n" +
                `  COMMENT ON DATABASE <database> IS 'vaultwarden deployment ${DEPLOYMENT}';`],
            ["another", "deployment: the database belongs to another deployment"],
        ]) {
            const database = await createDatabase({ deployment });
            const trips = await refused(t, database, release, 12, reason);
            assert.ok(await isEmpty(database));
            const statements = statementsOf(trips);
            assert.equal(statements.length, 1);
            assert.match(statements[0], /shobj_description/);
            assert.equal(trips.filter(({ kind }) => kind === "connect").length, 1);
        }
    });

    test("a schema that this version can't serve", async (t) => {
        const release = deploy();
        const newer = await createDatabase({ count: 40 });
        await newer.sql("INSERT INTO __diesel_schema_migrations (version) VALUES ('29990101000000')");
        await refused(t, newer, release, 12, "migration: the database has migrations this version doesn't know: 29990101000000");
        assert.equal((await appliedVersions(newer)).length, 41);

        const conflict = await createDatabase({ count: 40 });
        await conflict.sql("CREATE TABLE sends_otp (marker TEXT)");
        await refused(t, conflict, release, 1, "migration: failed");

        // The conversion of the second factors then fails, which would be a panic with the text of PostgreSQL
        const broken = await createDatabase({ count: migrations.length });
        await broken.sql("ALTER TABLE twofactor RENAME TO marker");
        await refused(t, broken, release, 1, "migration: failed");
    });

    test("an environment that isn't for this deployment", async (t) => {
        const database = await createDatabase();
        const release = deploy();
        const connections = async (...args) => (await refused(t, database, ...args)).length;
        const shared = "policy: SIGNUPS_ALLOWED is shared policy and can't be set in the environment";
        assert.equal(await connections({ ...release, SIGNUPS_ALLOWED: "true" }, 12, shared), 0);
        const libpq = "database: PGOPTIONS must not be set, as only DATABASE_URL may describe the connection";
        assert.equal(await connections({ ...release, PGOPTIONS: "-c role=marker" }, 12, libpq), 0);
        assert.ok(await isEmpty(database));
    });

    // It would migrate a database that it can't serve, before its peers are ready for that
    test("a server with the wrong release doesn't touch the database", async (t) => {
        const database = await createDatabase();
        const release = deploy();
        for (const pin of [sha256("another release"), otherEnd(release.VW_HA_POLICY_REVISION)]) {
            const trips = await refused(t, database, { ...release, VW_HA_POLICY_REVISION: pin }, 12,
                `policy: the release is not revision ${pin}`);
            assert.equal(trips.length, 0);
        }
        for (const [policy, header, reason] of [
            [{}, { contracts: { config: 1, database: 2, bus: 1, jobs: 1, auth_state: 1, availability: 1 } },
                "release pins a different database contract version"],
            [{ domain: "marker" }, {}, "invalid effective configuration: domain"],
        ]) assert.equal((await refused(t, database, deploy(policy, header), 12, `policy: ${reason}`)).length, 0);
        assert.ok(await isEmpty(database));
    });

    // Only the pool would run these statements, and then look for its tables in another schema than the migrations
    test("two servers refuse statements for each connection", async (t) => {
        const database = await createDatabase();
        await database.sql(`CREATE SCHEMA tenant AUTHORIZATION ${ROLE}`);
        const release = deploy({ database_conn_init: "SET search_path = tenant" });
        const reason = "policy: database_conn_init isn't supported on a managed server";
        const trips = await Promise.all([1, 2].map(() => refused(t, database, release, 12, reason)));
        assert.deepEqual(trips, [[], []]);
        assert.ok(await isEmpty(database));
        assert.ok(servers.slice(-2).every(({ log }) => !log.includes("tenant")));
    });

    test("a signing key that is missing or isn't that of the others", async (t) => {
        const database = await createDatabase();
        const own = join(root, "own");
        mkdirSync(own);
        const release = deploy({ rsa_key_filename: join(own, "key") });
        const untouched = async (...args) => {
            assert.equal((await refused(t, database, ...args)).length, 0, "it didn't connect");
            assert.ok(await isEmpty(database));
        };
        await untouched(release, 12, "signing key: no file at rsa_key_filename, and a managed server doesn't create one");
        assert.ok(!existsSync(join(own, "key.pem")), "no key was created");
        writeFileSync(join(own, "key.pem"), pem(), { mode: 0o600 });
        const different = "signing key: the file at rsa_key_filename isn't the one that the release names";
        await untouched(release, 12, different);
        writeFileSync(join(own, "key.pem"), key);
        const almost = deploy({ rsa_key_filename: join(own, "key") }, { signing_key: otherEnd(sha256(key)) });
        await untouched(almost, 12, different);
        // What was checked is what the server signs with. It reads the file once, as a pipe shows.
        rmSync(join(own, "key.pem"));
        execFileSync("mkfifo", [join(own, "key.pem")]);
        const given = writeFile(join(own, "key.pem"), key);
        const a = await replica(t, database, "site-a", deploy());
        const b = await replica(t, database, "site-b", release);
        await Promise.all([a.start(), b.start(), given]);
        await assertSameService(a.server, b.server);
    });

    // What a server ran of the migrations, and asked about the writer
    const ranMigrations = (trips) => statementsOf(trips).filter((sql) => migrations.some((migration) => migration.sql === sql));
    const roleChecks = (trips) => statementsOf(trips).filter((sql) => sql.includes("pg_is_in_recovery"));
    const connects = (trips) => trips.filter(({ kind }) => kind === "connect").length;
    const waitsForWriter = ({ server }) => {
        assert.equal(server.log.split(READ_ONLY).length, 2, "it says so once");
        for (const text of [LAUNCHED, "Managed release", "Job scheduler", WAITING]) assert.ok(!server.log.includes(text), text);
    };

    test("a server that loses its connection in a migration tries again", async (t) => {
        const release = deploy();
        const sql = migrations[40].sql;
        const migration = { test: (text) => text === sql };
        for (const [name, mode, statement, runs] of [
            ["before the migration", "cut", migration, 2],
            ["after the migration", "cut-after", migration, 2],
            ["before it is stored", "cut", /^COMMIT$/, 2],
            ["after it is stored", "cut-after", /^COMMIT$/, 1],
        ]) {
            const database = await createDatabase({ count: 40 });
            const own = await replica(t, database, "site-a", release);
            const fault = own.proxy.interrupt(mode, statement);
            const trips = await own.proxy.record(() => own.start());
            assert.ok(fault.fired, name);
            assert.equal(ranMigrations(trips).filter((text) => text === sql).length, runs, name);
            assert.deepEqual(await appliedVersions(database), versions, name);
            assert.ok(!own.server.log.includes("migration: failed"), name);
            await own.server.stop();
        }

        // As often as it tries to connect
        const database = await createDatabase({ count: 40 });
        const own = await replica(t, database, "site-a", release);
        own.proxy.interrupt("cut", migration, { always: true });
        const trips = await own.proxy.record(() => assert.rejects(own.start(), /The server exited/), { connections: true });
        assert.equal(own.server.exitCode, 1);
        assert.ok(own.server.log.includes("Error loading config:\n  database: unavailable\n\n"), own.server.log);
        assert.equal(connects(trips), 3);
        assert.deepEqual(await appliedVersions(database), versions.slice(0, 40));

        // The conversions panic if they can't read the second factors, so there it isn't tried again
        const current = await createDatabase({ count: migrations.length });
        const converting = await replica(t, current, "site-a", release);
        converting.proxy.interrupt("cut", /^SELECT .* FROM "twofactor"/);
        await assert.rejects(converting.start(), /The server exited/);
        assert.equal(converting.server.exitCode, 1);
        assert.ok(converting.server.log.includes("Error loading config:\n  migration: failed\n\n"), converting.server.log);
        await (await replica(t, current, "site-a", release)).start();
    });

    test("a database that stops being the writer before and after the checks with the lock", async (t) => {
        const release = deploy();
        // It applies to the transactions that sessions begin from then on, and is what the check in one sees at once
        const readOnly = async (enabled) => {
            const loaded = () => lab.db.sql("SELECT pg_conf_load_time()");
            const before = await loaded();
            await lab.db.sql(`ALTER SYSTEM ${enabled ? "SET default_transaction_read_only = on" : "RESET default_transaction_read_only"}`);
            await lab.db.sql("SELECT pg_reload_conf()");
            await until("the setting is loaded", async () => await loaded() !== before);
        };
        for (const [name, statement, applied] of [
            ["between the checks", /pg_try_advisory_xact_lock/, 40],
            ["in a step, which is stored", { test: (sql) => sql === migrations[40].sql }, 41],
        ]) {
            const database = await createDatabase({ count: 40 });
            const own = await replica(t, database, "site-a", { ...release, DB_CONNECTION_RETRIES: "60" });
            const held = own.proxy.interrupt("hold", statement);
            let started;
            const trips = await own.proxy.record(async () => {
                started = own.start();
                await Promise.race([held.held, started]);
                await readOnly(true);
                try {
                    own.proxy.clear();
                    await until("the server waits for the writer", () => own.server.log.includes(READ_ONLY));
                } finally {
                    await readOnly(false);
                }
            });
            assert.ok(ranMigrations(trips).length >= applied - 40, name);
            await started;
            assert.equal(own.server.log.split(READ_ONLY).length, 2, name);
            assert.deepEqual(await appliedVersions(database), versions, name);
            const at = (test) => trips.findIndex(({ kind, sql }) => kind === "execute" && test(sql));
            // Its first round ended where the database changed
            const end = at((sql) => sql === "ROLLBACK");
            assert.equal(ranMigrations(trips.slice(0, end)).length, applied - 40, name);
            await own.server.stop();
        }
    });

    // `after` looks at what these wrote
    test("nothing secret is logged at any level", async (t) => {
        const database = await createDatabase();
        const release = deploy({ log_level: "trace,vaultwarden::db::query_logger=debug", extended_logging: true });
        const { start, proxy } = await replica(t, database, "site-a", release);
        const server = await start();
        assert.ok(server.log.includes("[vaultwarden::db::query_logger][DEBUG] Establishing connection"));
        await signUp(new Recorder(server), "cfg05-trace");
        assert.ok(server.log.includes("[TRACE]"));
        // The pool logs the connections that it loses, and why it gets no others
        await proxy.stop();
        const { status } = await fetch(`${server.url}/api/config`);
        assert.equal(status, 200);
        await until("the pool logs an error", () => server.log.includes("can't be reached or refused the connection") ||
            fetch(`${server.url}/alive`).then(() => false, () => false), 30_000);
    });

    // The last, as they end with another PostgreSQL than they start with
    describe("a standby", () => {
        const pair = new WriterPair(lab.db);
        const release = deploy();
        let standbyUrl;

        before(async () => {
            await pair.seed();
            const port = (await lab.db.runtime.addressFor(5433)).split(":")[1];
            standbyUrl = (url) => Object.assign(new URL(url), { port }).href;
        });

        test("that stays one: the server gives up after as many tries as for one that it can't reach", async (t) => {
            for (const count of [40, migrations.length]) {
                const database = await createDatabase({ count });
                await until("the standby has the database", async () => await lab.db.sql(
                    "SELECT pg_last_wal_replay_lsn() = pg_last_wal_receive_lsn()", { port: 5433 }) === "t");
                const trips = await refused(t, { ...database, url: standbyUrl(database.url) }, release, 1, "database: not the writer");
                assert.equal(connects(trips), 3);
                assert.equal(roleChecks(trips).length, 3);
                const statements = statementsOf(trips);
                assert.match(statements[0], /shobj_description/);
                assert.ok(!statements.some((sql) => sql.includes("advisory")), "it doesn't ask for the lock");
                assert.deepEqual(ranMigrations(trips), []);
                waitsForWriter({ server: servers.at(-1) });
                assert.deepEqual(await appliedVersions(database), versions.slice(0, count));
            }
        });

        // One server is in a migration on the writer when that is killed. Another already waits for the standby.
        test("that is promoted: servers go on with the migrations there", async (t) => {
            const database = await createDatabase({ count: 40 });
            const env = { ...release, DB_CONNECTION_RETRIES: "60" };
            const a = await replica(t, database, "site-a", env);
            const b = await replica(t, { ...database, url: standbyUrl(database.url) }, "site-b", env);
            const sql = migrations[40].sql;
            const held = a.proxy.interrupt("hold", { test: (text) => text === sql });
            const startedA = a.start();
            await Promise.race([held.held, startedA]);
            const startedB = b.start();
            // Either can only fail once both are awaited below
            const started = Promise.all([startedA, startedB]);
            started.catch(() => {});
            await until("the other server waits for the writer", () => b.server?.log.includes(READ_ONLY), 10_000);
            waitsForWriter(b);
            await pair.stopPrimary(true);
            a.proxy.clear();
            assert.deepEqual((await pair.sql(5433, "SELECT 1")), "1");
            waitsForWriter(b);
            await pair.promote();
            await started;
            assert.ok(!a.server.log.includes("migration: failed"));
            assert.deepEqual(await appliedVersions(database), versions);
            await assertSameService(a.server, b.server);
        });
    });
});
