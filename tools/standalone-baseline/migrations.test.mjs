// Servers that share a PostgreSQL database and start on an older schema, with second factors in formats that the start
// converts. One of them migrates and converts, the others wait, and none serves or schedules anything before that.
// See docs/ha/DB-03-serialized-migrations.md.

import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { pbkdf2Sync, randomBytes, randomUUID } from "node:crypto";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { promisify } from "node:util";

import { Authenticator } from "./authenticators.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, encrypted, until } from "./lib.mjs";
import { PostgresProxy } from "./pg-proxy.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
const TEST_BIN = process.env.VW_BASELINE_TEST_BIN;
const ADMIN = process.env.VW_BASELINE_SQL_ADMIN?.split(" ");
// PgBouncer in transaction mode in front of the same PostgreSQL, for every database, and a psql that is connected to it
const POOLER_URL = process.env.VW_BASELINE_POOLER_URL;
const POOLER_SQL = process.env.VW_BASELINE_POOLER_SQL?.split(" ");
const skip = (EXTERNAL_URL || !DATABASE_URL?.startsWith("postgresql:")) && "needs servers of its own on PostgreSQL";

const DOMAIN = "http://localhost"; // WebAuthn needs a host name
const WEBAUTHN = 7;
const U2F = 4;
// As in src/db/bootstrap.rs
const LOCK = Buffer.from("vwmigrat").readBigInt64BE();
const WAITING = "Another server is migrating the database, waiting until it is done";
const SCHEDULED = "Job scheduler disabled.";

const folder = join(import.meta.dirname, "../../migrations/postgresql");
const migrations = readdirSync(folder).sort().map((name) => ({
    name,
    version: name.split("_")[0].replaceAll("-", ""),
    sql: readFileSync(join(folder, name, "up.sql"), "utf8"),
}));
const versions = migrations.map(({ version }) => version);
// What a version from before Vaultwarden had WebAuthn could have left
const older = migrations.filter(({ name }) => name < "2021-07");

// A connection of an administrator that stays open. `run` returns the lines that its statements print.
class Session {
    #child;
    #output = "";

    constructor(t, database, [command, ...args] = ADMIN) {
        this.#child = spawn(command, args);
        this.#child.stdout.on("data", (data) => (this.#output += data));
        this.#child.stderr.on("data", (data) => (this.#output += data));
        this.#child.stdin.on("error", () => {});
        t.after(() => this.close());
        if (database) this.#child.stdin.write(`\\connect ${database}\n`);
    }

    async run(statements) {
        const end = randomUUID();
        this.#output = "";
        this.#child.stdin.write(`${statements};\n\\echo ${end}\n`);
        await until("the statements are done", () => this.#output.includes(end) || this.#child.exitCode !== null);
        const [output] = this.#output.split(end);
        assert.ok(this.#output.includes(end) && !output.includes("ERROR"), this.#output);
        return output.split("\n").filter(Boolean);
    }

    // Its locks end with it
    async close() {
        if (this.#child.exitCode !== null) return;
        const closed = new Promise((resolve) => this.#child.once("close", resolve));
        this.#child.stdin.end();
        await closed;
    }
}

// A database of its own for each test, with the migrations in `applied`
async function createDatabase(t, applied = []) {
    const name = `migrations_${randomBytes(6).toString("hex")}`;
    const admin = new Session(t);
    await admin.run(`CREATE DATABASE ${name}`);
    t.after(() => new Session(t).run(`DROP DATABASE ${name} WITH (FORCE)`));
    const url = new URL(DATABASE_URL);
    url.pathname = `/${name}`;
    const session = new Session(t, name);
    await session.run("CREATE TABLE __diesel_schema_migrations (version VARCHAR(50) PRIMARY KEY NOT NULL, " +
        "run_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)");
    for (const { version, sql } of applied) {
        await session.run(`BEGIN;\n${sql};\nINSERT INTO __diesel_schema_migrations (version) VALUES ('${version}'); COMMIT`);
    }
    return { url: url.href, name, sql: (statements) => session.run(statements) };
}

const appliedVersions = ({ sql }) => sql("SELECT version FROM __diesel_schema_migrations ORDER BY xmin::text::bigint");

const quote = (text) => `'${text.replaceAll("'", "''")}'`;
const factorsOf = async ({ sql }, account) =>
    Object.fromEntries((await sql(`SELECT json_build_object('type', atype, 'data', data) FROM twofactor WHERE user_uuid = '${account.id}' AND atype < 1000`))
        .map((row) => JSON.parse(row)).map(({ type, data }) => [type, JSON.parse(data)]));

// An account as an old server stored it, whose second factor is a security key in the format `kind`
async function oldAccount({ sql }, name, kind) {
    const authenticator = new Authenticator(DOMAIN);
    const registered = authenticator.register({ user: { id: "c3ludGhldGlj" }, challenge: "c3ludGhldGlj" });
    // The attestation ends with the coordinates of the public key, each after two bytes of its length and one of its name
    const attestation = Buffer.from(registered.response.attestationObject, "base64url");
    const [x, y] = [attestation.subarray(-67, -35), attestation.subarray(-32)];
    const keyId = Buffer.from(registered.id, "base64url");

    const id = randomUUID();
    const salt = randomBytes(64);
    // Fewer than today, so that the first login replaces the hash as well
    const iterations = 100_000;
    const hash = pbkdf2Sync(PASSWORD_HASH, salt, iterations, 32, "sha256");
    const email = `${name}@example.com`;
    await sql(`INSERT INTO users (uuid, created_at, updated_at, email, name, password_hash, salt, password_iterations, akey,
        security_stamp, equivalent_domains, excluded_globals) VALUES ('${id}', now(), now(), '${email}', '${name}',
        '\\x${hash.toString("hex")}', '\\x${salt.toString("hex")}', ${iterations}, '${encrypted("user key")}', '${randomUUID()}', '[]', '[]')`);

    const stored = kind === U2F
        ? [{
            id: 1,
            name: "synthetic key",
            reg: {
                keyHandle: [...keyId],
                pubKey: [4, ...x, ...y],
                attestationCert: null,
                deviceName: null,
            },
            counter: 1,
            compromised: false,
            migrated: null,
        }]
        // As version 3 of webauthn-rs had it
        : [{
            id: 1,
            name: "synthetic key",
            migrated: false,
            credential: {
                cred_id: keyId.toString("base64url"),
                cred: { type_: "ES256", key: { EC_EC2: { curve: "SECP256R1", x: x.toString("base64url"), y: y.toString("base64url") } } },
                counter: 1,
                verified: false,
                registration_policy: "discouraged",
            },
        }];
    await sql(`INSERT INTO twofactor (uuid, user_uuid, atype, enabled, data) VALUES ('${randomUUID()}', '${id}', ${kind}, TRUE, ${quote(JSON.stringify(stored))})`);
    return { id, name, email, authenticator, stored };
}

const loginForm = (account, device, extra) => ({
    grant_type: "password",
    username: account.email,
    password: PASSWORD_HASH,
    scope: "api offline_access",
    client_id: "web",
    deviceType: "9",
    deviceIdentifier: device.id,
    deviceName: device.name,
    ...extra,
});

// Logs in with the security key, and returns the last answer
async function loginWithKey(server, account) {
    const device = new Recorder(server).device(account, "synthetic device");
    const { body } = await device.tokenRequest(loginForm(account, device));
    const options = body.TwoFactorProviders2?.[WEBAUTHN];
    assert.ok(options, JSON.stringify(body));
    const answer = JSON.stringify(account.authenticator.sign(options));
    return device.tokenRequest(loginForm(account, device, { twoFactorProvider: WEBAUTHN, twoFactorToken: answer }));
}

// Starts a server without waiting until it is ready, as `{ server, ready }`
function launch(t, url, env = {}) {
    let server;
    const ready = Server.start({ DOMAIN, DATABASE_URL: url, JOB_POLL_INTERVAL_MS: "0", ...env }, (created) => (server = created));
    ready.catch(() => {});
    t.after(() => server.stop());
    return { server, ready };
}

// `url` is where the servers reach the database
async function hangDuringMigration(t, database, url) {
    const proxy = await PostgresProxy.start(url);
    t.after(() => proxy.stop());
    const fault = proxy.interrupt("hold", /^INSERT INTO "__diesel_schema_migrations"/, { skip: 7 });
    const first = launch(t, proxy.url);
    await fault.held;
    const second = launch(t, url);
    await until("the other waits", () => second.server.log.includes(WAITING));
    await until("the other is ready", () => listens(second.server), 55_000);
    assert.deepEqual(await appliedVersions(database), versions);
    // It can't go on with what it was doing
    fault.release();
    await assert.rejects(first.ready, /^Error: The server exited:/);
    assert.match(first.server.log, /panicked at 'Error running migrations: /);
    assert.equal(first.server.exitCode, 101);
    assert.deepEqual(await appliedVersions(database), versions);
}

const listens = ({ url }) => fetch(`${url}/alive`).then(() => true, () => false);

// That it neither serves nor schedules
async function assertNotReady(server) {
    assert.ok(!server.log.includes(SCHEDULED), server.log);
    assert.ok(!(await listens(server)), server.log);
}

// That only one connection at a time did what the lock is for, from what all servers sent. And that each did it inside of
// a transaction that got the lock first, which is all that a connection pooler keeps together. Returns how many did.
function assertTookTurns(events) {
    const transactions = new Map();
    const done = new Set();
    let holder;
    for (const { connection, kind, sql = "" } of events) {
        if (kind === "ping" || kind === "connect") continue;
        if (sql === "BEGIN") {
            transactions.set(connection, { asked: false });
        } else if (sql === "COMMIT" || sql === "ROLLBACK" || kind === "disconnect") {
            transactions.delete(connection);
            if (holder === connection) holder = undefined;
        } else if (sql.includes("pg_try_advisory_xact_lock")) {
            transactions.get(connection).asked = true;
        } else if (/advisory/.test(sql) && !/pg_locks/.test(sql)) {
            assert.fail(`A lock that the end of the transaction doesn't release: ${sql}`);
        } else if (/__diesel_schema_migrations|"twofactor"/.test(sql) && kind === "execute") {
            assert.ok(transactions.get(connection)?.asked, `Without the lock: ${sql}`);
            holder ??= connection;
            assert.equal(connection, holder, sql);
            done.add(connection);
        }
    }
    assert.equal(holder, undefined);
    return done.size;
}

const countOf = (events, pattern) => events.filter(({ kind, sql }) => kind === "execute" && pattern.test(sql)).length;

// Each test has servers and a database of its own, and mostly waits
describe("servers on one PostgreSQL database", { skip, concurrency: 4 }, () => {
    for (const [schema, applied] of [["an empty database", []], ["an older schema", older]]) {
        test(`that start together on ${schema}`, async (t) => {
            const database = await createDatabase(t, applied);
            const accounts = applied.length
                ? [await oldAccount(database, "u2f", U2F), await oldAccount(database, "webauthn", WEBAUTHN)]
                : [];
            const proxy = await PostgresProxy.start(database.url);
            t.after(() => proxy.stop());
            // The first is held up once it has the lock, so that the others get to ask for it
            proxy.interrupt("hold", /^CREATE TABLE IF NOT EXISTS __diesel_schema_migrations/);
            const servers = [];
            const waiting = () => servers.filter(({ log }) => log.includes(WAITING));
            const events = await proxy.record(async () => {
                servers.push(...Array.from({ length: 3 }, () => launch(t, proxy.url).server));
                await until("all but one wait", () => waiting().length === 2);
                for (const server of servers) await assertNotReady(server);
                proxy.clear();
                await until("all servers listen", async () => (await Promise.all(servers.map(listens))).every(Boolean), 60_000);
            }, { connections: true });

            assert.equal(assertTookTurns(events), 3);
            assert.equal(countOf(events, /^INSERT INTO "__diesel_schema_migrations"/), versions.length - applied.length);
            assert.deepEqual(await appliedVersions(database), versions);
            // The row of each account, and a new one for that with the U2F key
            assert.equal(countOf(events, /^UPDATE "twofactor"/), accounts.length);
            assert.equal(countOf(events, /^INSERT INTO "twofactor"/), accounts.length / 2);
            for (const server of servers) {
                // Once and after the migrations
                assert.equal(server.log.split(SCHEDULED).length, 2, server.log);
                assert.doesNotMatch(server.log, /ERROR|WARN/);
            }
            for (const account of accounts) {
                const factors = await factorsOf(database, account);
                assert.equal(factors[WEBAUTHN].length, 1);
                assert.equal(factors[WEBAUTHN][0].credential.cred.counter, 1);
                if (account.name === "u2f") assert.deepEqual(factors[U2F], [{ ...account.stored[0], migrated: true }]);
                // The key still works, on each server. The first login also replaces the hash of the password.
                for (const server of servers) {
                    const { status, body } = await loginWithKey(server, account);
                    assert.equal(status, 200, JSON.stringify(body));
                }
                const [iterations] = await database.sql(`SELECT password_iterations FROM users WHERE uuid = '${account.id}'`);
                assert.equal(iterations, "600000");
            }
        });
    }

    // The server dies, and not only its connection. What it stored before stays, what it was doing doesn't.
    for (const [step, statement, skipped] of [
        ["a migration", /^INSERT INTO "__diesel_schema_migrations"/, 7],
        ["the conversions", /^INSERT INTO "twofactor"/, 0],
    ]) {
        test(`one is killed during ${step}`, async (t) => {
            const database = await createDatabase(t, older);
            const account = await oldAccount(database, "u2f", U2F);
            const proxy = await PostgresProxy.start(database.url);
            t.after(() => proxy.stop());
            const fault = proxy.interrupt("hold", statement, { skip: skipped });
            const first = launch(t, proxy.url);
            await fault.held;

            const second = launch(t, database.url);
            await until("the other waits", () => second.server.log.includes(WAITING));
            for (const { server } of [first, second]) await assertNotReady(server);
            const before = await appliedVersions(database);
            assert.deepEqual(before, versions.slice(0, step === "a migration" ? older.length + skipped : versions.length));
            assert.deepEqual(await factorsOf(database, account), { [U2F]: account.stored });

            await first.server.terminate("SIGKILL");
            await second.ready;
            assert.deepEqual(await appliedVersions(database), versions);
            const factors = await factorsOf(database, account);
            assert.deepEqual([factors[U2F][0].migrated, factors[WEBAUTHN].length], [true, 1]);
            assert.equal((await loginWithKey(second.server, account)).status, 200);
        });
    }

    // It is there, and so is its connection. PostgreSQL ends its session once it sent nothing for 30 seconds.
    test("one hangs during a migration", async (t) => {
        const database = await createDatabase(t, older);
        await hangDuringMigration(t, database, database.url);
    });

    for (const [step, breakIt, error, repair] of [
        [
            "a migration",
            () => "CREATE TABLE sends_otp (conflict TEXT)",
            /panicked at 'Error running migrations: QueryError\(DieselMigrationName \{ name: "2026-06-18-120000_add_sends_emails".*': src\/db\/mod\.rs:\d+\n/,
            () => "DROP TABLE sends_otp",
        ],
        [
            "a conversion",
            ({ id }) => `UPDATE twofactor SET data = '[{}]' WHERE user_uuid = '${id}'`,
            /panicked at 'called `Result::unwrap\(\)` on an `Err` value: [^]*missing field `id`[^]*?': src\/main\.rs:\d+\n/,
            ({ id, stored }) => `UPDATE twofactor SET data = ${quote(JSON.stringify(stored))} WHERE user_uuid = '${id}'`,
        ],
    ]) {
        test(`all stop if ${step} fails, and start once it is repaired`, async (t) => {
            const database = await createDatabase(t, older);
            const account = await oldAccount(database, "u2f", U2F);
            await database.sql(breakIt(account));
            const servers = Array.from({ length: 3 }, () => launch(t, database.url));
            for (const { server, ready } of servers) {
                await assert.rejects(ready, /^Error: The server exited:/);
                assert.match(server.log, error);
                assert.doesNotMatch(server.log, /retrying|Job scheduler|Rocket has launched/);
                // As it is without the lock
                assert.equal(server.exitCode, 101);
            }

            await database.sql(repair(account));
            const { server } = launch(t, database.url);
            await until("it listens", () => listens(server), 60_000);
            assert.deepEqual(await appliedVersions(database), versions);
            assert.equal((await loginWithKey(server, account)).status, 200);
        });
    }

    // A server without the lock, such as one of an older version, stores a login in between
    for (const [name, kind] of [["U2F", U2F], ["WebAuthn", WEBAUTHN]]) {
        test(`a ${name} key that changes while it is converted`, async (t) => {
            const database = await createDatabase(t, older);
            const account = await oldAccount(database, "first", kind);
            const proxy = await PostgresProxy.start(database.url);
            t.after(() => proxy.stop());
            const fault = proxy.interrupt("hold", /^UPDATE "twofactor"/);
            const { server, ready } = launch(t, proxy.url);
            await fault.held;
            const [key] = structuredClone(account.stored);
            (key.credential ?? key).counter = 5;
            await database.sql(`UPDATE twofactor SET data = ${quote(JSON.stringify([key]))} WHERE user_uuid = '${account.id}'`);
            proxy.clear();
            await ready;
            const factors = await factorsOf(database, account);
            assert.equal(factors[WEBAUTHN][0].credential.cred.counter, 5);
            if (kind === U2F) assert.deepEqual(factors[U2F], [{ ...key, migrated: true }]);
            // The next signature is the sixth
            for (let i = 0; i < 4; i++) account.authenticator.sign({ challenge: "c3ludGhldGlj" });
            assert.equal((await loginWithKey(server, account)).status, 200);
        });
    }

    test("the conversions have the settings of DATABASE_CONN_INIT, and the migrations don't", async (t) => {
        const database = await createDatabase(t, older);
        const role = `${database.name}_role`;
        await database.sql(`CREATE ROLE ${role} SUPERUSER`);
        t.after(() => new Session(t).run(`DROP ROLE ${role}`));
        const accounts = [await oldAccount(database, "first", U2F), await oldAccount(database, "second", WEBAUTHN)];
        const settings = "current_user || ' ' || current_setting('search_path')";
        await database.sql(`CREATE TABLE written_by (subject TEXT, settings TEXT);
            CREATE FUNCTION record_settings() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                INSERT INTO public.written_by VALUES (TG_TABLE_NAME, ${settings}); RETURN NULL; END $$;
            CREATE TRIGGER record_settings AFTER INSERT OR UPDATE ON twofactor FOR EACH ROW EXECUTE FUNCTION record_settings();
            CREATE TRIGGER record_settings AFTER INSERT ON __diesel_schema_migrations FOR EACH ROW EXECUTE FUNCTION record_settings()`);
        const { ready } = launch(t, database.url, { DATABASE_CONN_INIT: `SET ROLE ${role}; SET search_path TO public, pg_temp` });
        await ready;
        const [user] = await database.sql("SELECT current_user");
        assert.deepEqual(await database.sql("SELECT DISTINCT subject || ' ' || settings FROM written_by ORDER BY 1"), [
            `__diesel_schema_migrations ${user} "$user", public`,
            `twofactor ${role} public, pg_temp`,
        ]);
        for (const account of accounts) assert.ok((await factorsOf(database, account))[WEBAUTHN]);
    });

    test("one waits for longer than a round", async (t) => {
        const database = await createDatabase(t, older);
        const holder = new Session(t, database.name);
        await holder.run(`SELECT pg_advisory_lock(${LOCK})`);
        const [pid] = await holder.run("SELECT pg_backend_pid()");
        const waiting = launch(t, database.url, { DB_CONNECTION_RETRIES: "1" });
        const stopped = launch(t, database.url);
        const message = `Another server is still migrating the database (PostgreSQL process ${pid}). This one isn't ready and keeps waiting`;
        await until("a round is over", () => waiting.server.log.includes(message), 45_000);
        // Into the next
        await until("it waits again", () => waiting.server.log.split(WAITING).length === 3);
        await assertNotReady(waiting.server);
        assert.deepEqual(await appliedVersions(database), older.map(({ version }) => version));

        // Nothing holds up the end of a server that waits
        assert.deepEqual(await stopped.server.terminate(), { exitCode: null, signal: "SIGTERM" });
        await holder.close();
        await waiting.ready;
        assert.deepEqual(await appliedVersions(database), versions);
    });

    // From a newer version, a fork, or an administrator. One is older than the last that this build has.
    for (const [name, refuses] of [["starts with a warning", false], ["stops if it is told to refuse that", true]]) {
        const needsTests = refuses && !TEST_BIN && { skip: "needs VW_BASELINE_TEST_BIN" };
        test(`one that doesn't know all migrations of the database ${name}`, { ...needsTests }, async (t) => {
            // More than one is missing, as the warning comes only once
            const database = await createDatabase(t, older);
            const unknown = ["20250514120000", "29990101000000"];
            await database.sql(`ALTER TABLE users_organizations ADD COLUMN another TEXT;
                INSERT INTO __diesel_schema_migrations (version) VALUES ${unknown.map((version) => `('${version}')`)}`);
            const applied = await appliedVersions(database);
            if (refuses) {
                const args = ["--ignored", "--exact", "db::tests::a_refused_schema_ends_the_process"];
                const env = { ...process.env, DATABASE_URL: database.url };
                await assert.rejects(promisify(execFile)(TEST_BIN, args, { env }), { code: 12 });
                assert.deepEqual(await appliedVersions(database), applied);
            } else {
                const { server, ready } = launch(t, database.url);
                await ready;
                const warning = `[vaultwarden::db::postgresql_migrations][WARN] The database has migrations that this version of Vaultwarden doesn't know: ${unknown.join(", ")}. `;
                assert.equal(server.log.split(warning).length, 2, server.log);
                assert.equal(server.log.split(SCHEDULED).length, 2);
                const all = (await appliedVersions(database)).filter((version) => !unknown.includes(version));
                assert.equal(all.length, migrations.length);
            }
        });
    }

    // Databases that are only compatible with PostgreSQL can lack the function, here because it has another name
    for (const [name, refuses] of [["starts with a warning", false], ["stops if it is told to refuse that", true]]) {
        const needsTests = refuses && !TEST_BIN && { skip: "needs VW_BASELINE_TEST_BIN" };
        test(`one whose database has no advisory locks ${name}`, { ...needsTests }, async (t) => {
            const database = await createDatabase(t, older);
            const accounts = [await oldAccount(database, "first", U2F), await oldAccount(database, "second", WEBAUTHN)];
            await database.sql("ALTER FUNCTION pg_catalog.pg_try_advisory_xact_lock(bigint) RENAME TO no_advisory_lock");
            if (refuses) {
                const args = ["--ignored", "--exact", "db::tests::a_refused_schema_ends_the_process"];
                const env = { ...process.env, DATABASE_URL: database.url };
                await assert.rejects(promisify(execFile)(TEST_BIN, args, { env }), { code: 12 });
                assert.deepEqual(await appliedVersions(database), older.map(({ version }) => version));
                return;
            }
            // Also a second time, when nothing is missing
            for (let start = 0; start < 2; start++) {
                const { server, ready } = launch(t, database.url);
                await ready;
                const warning = "[vaultwarden::db::bootstrap::postgresql_lock][WARN] The database has no advisory locks, so migrations are not serialized: ";
                assert.equal(server.log.split(warning).length, 2, server.log);
                assert.equal(server.log.split(SCHEDULED).length, 2);
                assert.deepEqual(await appliedVersions(database), versions);
                for (const account of accounts) assert.equal((await loginWithKey(server, account)).status, 200);
                await server.stop();
            }
        });
    }

    // What is converted at the first use, when nobody holds the lock
    test("a login doesn't undo what happened on another server since it began", async (t) => {
        const database = await createDatabase(t, older);
        const accounts = [await oldAccount(database, "first", WEBAUTHN), await oldAccount(database, "second", WEBAUTHN)];
        const proxy = await PostgresProxy.start(database.url);
        t.after(() => proxy.stop());
        const { server, ready } = launch(t, proxy.url);
        await ready;

        // The counter of the key. Meanwhile the account removes the key, which then can't log in any more.
        const [account] = accounts;
        const key = `user_uuid = '${account.id}' AND atype = ${WEBAUTHN}`;
        let fault = proxy.interrupt("hold", /^UPDATE "twofactor"/);
        let login = loginWithKey(server, account);
        await fault.held;
        await database.sql(`DELETE FROM twofactor WHERE ${key}`);
        proxy.clear();
        assert.equal((await login).status, 400);
        assert.deepEqual(await database.sql(`SELECT data FROM twofactor WHERE ${key}`), []);

        // The iterations of the password's hash. Meanwhile the account gets another password.
        const other = accounts[1];
        fault = proxy.interrupt("hold", /^UPDATE "users" SET .*"password_iterations"/);
        const device = new Recorder(server).device(other, "synthetic device");
        login = device.tokenRequest(loginForm(other, device));
        await fault.held;
        await database.sql(`UPDATE users SET password_hash = '\\x1234' WHERE uuid = '${other.id}'`);
        proxy.clear();
        await login;
        const [row] = await database.sql(`SELECT password_iterations || ' ' || encode(password_hash, 'hex') FROM users WHERE uuid = '${other.id}'`);
        assert.equal(row, "100000 1234");
    });
});

// A pooler in transaction mode gives each transaction whatever connection to PostgreSQL is free. What isn't part of one is
// lost, or stays for somebody else. It only does that if others use the pool as well.
const needsPooler = skip || (!(POOLER_URL && POOLER_SQL) && "needs VW_BASELINE_POOLER_URL and VW_BASELINE_POOLER_SQL");
describe("servers behind a connection pooler in transaction mode", { skip: needsPooler }, () => {
    const through = ({ name }) => Object.assign(new URL(POOLER_URL), { pathname: `/${name}` }).href;

    // Runs `action` while clients with short transactions keep the pool busy. It gets how many they have done so far.
    async function inBusyPool(t, { name }, action) {
        let [done, isOver] = [0, false];
        const clients = Array.from({ length: 6 }, async (_, i) => {
            const session = new Session(t, name, POOLER_SQL);
            for (; !isOver; done++) {
                await session.run(`BEGIN; SELECT pg_sleep(${0.01 * (1 + ((done + i) % 4))}); COMMIT`);
                await new Promise((resolve) => setTimeout(resolve, (done * 7) % 20));
            }
        });
        try {
            await until("the pool is busy", () => done > 20);
            await action(() => done);
        } finally {
            isOver = true;
            await Promise.all(clients);
        }
    }

    // Also of those whose client is gone
    const locksOf = async ({ sql }) =>
        Number((await sql("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"))[0]);

    test("three start together on an older schema", async (t) => {
        const database = await createDatabase(t, older);
        const accounts = [await oldAccount(database, "u2f", U2F), await oldAccount(database, "webauthn", WEBAUTHN)];
        const proxy = await PostgresProxy.start(through(database));
        t.after(() => proxy.stop());
        let servers;
        const events = await proxy.record(() => inBusyPool(t, database, async (traffic) => {
            const before = traffic();
            servers = Array.from({ length: 3 }, () => launch(t, proxy.url));
            await Promise.all(servers.map(({ ready }) => ready));
            assert.ok(traffic() > before + 20);
        }), { connections: true });
        assert.equal(assertTookTurns(events), 3);
        assert.deepEqual(await appliedVersions(database), versions);
        assert.equal(countOf(events, /^UPDATE "twofactor"/), 2);
        for (const { server } of servers) assert.doesNotMatch(server.log, /ERROR|WARN/);
        for (const account of accounts) {
            assert.equal((await factorsOf(database, account))[WEBAUTHN].length, 1);
            assert.equal((await loginWithKey(servers[0].server, account)).status, 200);
        }
        assert.equal(await locksOf(database), 0);
    });

    test("one is killed during a migration", async (t) => {
        const database = await createDatabase(t, older);
        const proxy = await PostgresProxy.start(through(database));
        t.after(() => proxy.stop());
        await inBusyPool(t, database, async () => {
            const fault = proxy.interrupt("hold", /^INSERT INTO "__diesel_schema_migrations"/, { skip: 7 });
            const first = launch(t, proxy.url);
            await fault.held;
            const second = launch(t, through(database));
            await until("the other waits", () => second.server.log.includes(WAITING));
            await assertNotReady(second.server);
            assert.equal(await locksOf(database), 1);
            assert.equal((await appliedVersions(database)).length, older.length + 7);

            await first.server.terminate("SIGKILL");
            await second.ready;
        });
        assert.deepEqual(await appliedVersions(database), versions);
        assert.equal(await locksOf(database), 0);
    });

    test("one hangs during a migration", async (t) => {
        const database = await createDatabase(t, older);
        await inBusyPool(t, database, () => hangDuringMigration(t, database, through(database)));
        assert.equal(await locksOf(database), 0);
    });

    // As a standalone server has always been able to
    test("a single one starts again and again", async (t) => {
        const database = await createDatabase(t);
        await inBusyPool(t, database, async () => {
            for (let i = 0; i < 12; i++) {
                const { server, ready } = launch(t, through(database));
                await ready;
                assert.doesNotMatch(server.log, /ERROR|WARN|Another server/);
                await server.terminate(i % 3 ? "SIGTERM" : "SIGKILL");
                assert.equal(await locksOf(database), 0);
            }
        });
        assert.deepEqual(await appliedVersions(database), versions);
    });
});

test("the lock and the conversions by themselves", { skip: skip || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN") }, async () => {
    const { stdout } = await promisify(execFile)(TEST_BIN, ["--ignored", "db::tests::postgresql::"]);
    assert.match(stdout, /test result: ok\. [1-9]\d* passed; 0 failed/);
});
