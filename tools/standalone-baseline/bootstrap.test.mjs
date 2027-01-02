// What a server sends to PostgreSQL, MySQL or MariaDB from its start until it is ready, on an empty and on a migrated
// database. With SQLite, tests/database_bootstrap.rs checks the same. See docs/ha/DB-02-database-bootstrap.md.
//
// Each test has a database of its own, which starts empty. One that needs a migrated database migrates it first.

import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFileSync, readdirSync } from "node:fs";
import { connect } from "node:net";
import { join } from "node:path";
import { before, test } from "node:test";
import { promisify } from "node:util";

import { EXTERNAL_URL, Server, matchesExpected, until } from "./lib.mjs";
import { PostgresProxy } from "./pg-proxy.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
// The unit tests, as `cargo test --no-run` builds them
const TEST_BIN = process.env.VW_BASELINE_TEST_BIN;
const backend = DATABASE_URL?.startsWith("postgresql:") ? "postgresql" : "mysql";
// The command line client of the database, as a user that can create databases. Set by run.sh.
const ADMIN = process.env.VW_BASELINE_SQL_ADMIN_ARGS
    ? JSON.parse(process.env.VW_BASELINE_SQL_ADMIN_ARGS)
    : process.env.VW_BASELINE_SQL_ADMIN?.split(" ");
const options = { skip: (EXTERNAL_URL || !DATABASE_URL) && "needs a server of its own on a database server" };

const ENV = {
    // One connection, as the pool opens several at the same time
    DATABASE_MIN_CONNS: "1",
    DATABASE_MAX_CONNS: "1",
    JOB_POLL_INTERVAL_MS: "0",
};
const LOG_QUERIES = { LOG_LEVEL: "info,vaultwarden::db::query_logger=debug" };

const folder = join(import.meta.dirname, "../../migrations", backend);
const migrations = readdirSync(folder).sort().map((name) => ({
    version: name.split("_")[0].replaceAll("-", ""),
    sql: readFileSync(join(folder, name, "up.sql"), "utf8"),
}));

// Replaces what the migrations do with one line, if all ran once and in order. A new migration then doesn't change what is
// expected. `steps` tells what a migration does, and that is the same for each but for the first.
function foldMigrations(log, description, steps) {
    const all = migrations.flatMap((migration, i) => steps(migration, i === 0));
    const start = log.findIndex((_, i) => all.every((entry, k) => log[i + k] === entry));
    return start < 0 ? log : log.toSpliced(start, all.length, `<each migration in order: ${description}>`);
}

// As Rust shows a string
const quoted = (sql) => `"${sql.replace(/["\\]/g, "\\$&").replaceAll("\n", "\\n").replaceAll("\t", "\\t").replaceAll("\r", "\\r")}"`;

// The log of the server from its banner until it listens, without what differs between runs
function logOf(server, url) {
    const log = server.log.split("-/\n\n")[1].split("\n");
    const entries = log.slice(0, 1 + log.findIndex((line) => line.includes("Rocket has launched"))).map((line) =>
        line.replace(/^\[[\d :.-]+\]/, "")
            // One that takes a second or more has another level
            .replace(/\[(?:DEBUG|INFO|WARN)\] (?:SLOW )?QUERY \[[^\]]+\]/, "[DEBUG] QUERY")
            .replaceAll(url, "<url>")
            .replace(/(from http:\/\/127\.0\.0\.1):\d+/, "$1:<port>")
            .replace(/'[^']*(rsa_key\.pem)'/, "'<data>/$1'"));
    const query = (text) => `[vaultwarden::db::query_logger][DEBUG] QUERY: ${text}`;
    const insert = "INSERT INTO `__diesel_schema_migrations` (`version`) VALUES (?)";
    return foldMigrations(entries, "BEGIN, its up.sql, the INSERT of its version, COMMIT", ({ version, sql }) => [
        query('"BEGIN"'),
        query(quoted(sql)),
        query(`Query { sql: "${insert}", binds: [MigrationVersion("${version}")] }`),
        query('"COMMIT"'),
    ]);
}

// The messages that PostgreSQL gets, with the connection that they are on
function messagesOf(events) {
    const sent = events.map(({ kind, sql, connection }) => `${connection} ${kind}${sql ? ` ${sql}` : ""}`);
    const insert = 'INSERT INTO "__diesel_schema_migrations" ("version") VALUES ($1)';
    const restoreSearchPath = "1 execute SELECT set_config('search_path', $1, false)";
    const description = "BEGIN, take the lock, read which are missing, read search_path, SAVEPOINT, its up.sql, " +
        "restore search_path, the INSERT of its version, RELEASE, restore search_path, COMMIT";
    const versions = '"__diesel_schema_migrations"."version"';
    const select = `SELECT ${versions} FROM "__diesel_schema_migrations" ORDER BY ${versions} DESC`;
    const start = sent.findIndex((entry) => entry === "1 execute BEGIN");
    // As they are in the last step, which finds no migration
    const [lock, create] = [sent[start + 2], sent[start + 3]];
    return foldMigrations(sent, description, ({ sql }, first) => [
        "1 execute BEGIN",
        "1 execute SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        lock,
        create,
        ...(first ? [`1 prepare ${select}`] : []),
        `1 execute ${select}`,
        "1 execute SELECT current_setting('search_path')",
        "1 execute SAVEPOINT diesel_savepoint_1",
        `1 execute ${sql}`,
        restoreSearchPath,
        ...(first ? [`1 prepare ${insert}`] : []),
        `1 execute ${insert}`,
        "1 execute RELEASE SAVEPOINT diesel_savepoint_1",
        restoreSearchPath,
        "1 execute COMMIT",
    ]);
}

// A container counts as healthy while it still sets its database up, which it does without listening on its port. Other
// fixtures don't notice, as the server tries again. Here that would be part of the transcript.
before(() => options.skip || until("the database answers", () => new Promise((resolve) => {
    const { hostname, port } = new URL(DATABASE_URL);
    const socket = connect(Number(port), hostname);
    // MySQL speaks first, PostgreSQL answers whether it takes TLS
    if (backend === "postgresql") socket.write(Buffer.from([0, 0, 0, 8, 4, 210, 22, 47]));
    socket.setTimeout(1_000, () => socket.destroy());
    socket.once("data", () => {
        resolve(true);
        socket.destroy();
    });
    socket.once("error", () => {});
    socket.once("close", () => resolve(false));
}), 60_000));

// Runs statements as an administrator and returns the lines that they print
async function admin(statements) {
    if (!ADMIN) throw new Error("VW_BASELINE_SQL_ADMIN isn't set, see run.sh");
    const child = spawn(ADMIN[0], ADMIN.slice(1), { timeout: 15_000 });
    let [output, errors] = ["", ""];
    child.stdout.on("data", (data) => (output += data));
    child.stderr.on("data", (data) => (errors += data));
    child.stdin.end(statements);
    const status = await new Promise((resolve, reject) => child.once("error", reject).once("close", resolve));
    assert.equal(status, 0, errors);
    return output.split("\n").filter(Boolean);
}

// For the command line client, which starts in the database of the other fixtures
const selectDatabase = (url) => {
    const name = new URL(url).pathname.slice(1);
    return backend === "mysql" ? `USE ${name};\n` : `\\connect ${name}\n`;
};

// Creates an empty database for one test, and returns its URL
async function emptyDatabase(t) {
    const url = new URL(DATABASE_URL);
    const name = `bootstrap_${randomBytes(6).toString("hex")}`;
    url.pathname = `/${name}`;
    const [grant, force] = backend === "mysql" ? [`GRANT ALL ON ${name}.* TO '${url.username}'@'%';`, ""] : ["", " WITH (FORCE)"];
    await admin(`CREATE DATABASE ${name};\n${grant}\n`);
    t.after(() => admin(`DROP DATABASE ${name}${force};\n`));
    return url.href;
}

async function start(t, url, env) {
    const server = await Server.start({ ...ENV, DATABASE_URL: url, ...env });
    t.after(() => server.stop());
    return server;
}

async function migratedDatabase(t) {
    const url = await emptyDatabase(t);
    await (await start(t, url)).stop();
    return url;
}

// Starts a server and returns what each of its connections does, in order, as "<connection> <kind> <statement>", until it
// is ready. That of PostgreSQL is from the proxy. That of MySQL and MariaDB is from their general log, as the log of the
// server itself doesn't show which connection a statement is on, nor when one is closed.
async function connectionsOf(t, url, env) {
    if (backend === "postgresql") {
        const proxy = await PostgresProxy.start(url);
        t.after(() => proxy.stop());
        let server;
        const events = await proxy.record(async () => (server = await start(t, proxy.url, env)), { connections: true });
        await server.stop();
        return messagesOf(events);
    }
    const before = "SET GLOBAL general_log = OFF; SET GLOBAL log_output = 'TABLE'; TRUNCATE mysql.general_log;";
    await admin(`${before} SET GLOBAL general_log = ON;\n`);
    try {
        await (await start(t, url, env)).stop();
    } finally {
        await admin("SET GLOBAL general_log = OFF;\n");
    }
    const rows = await admin("SELECT thread_id, command_type, CONVERT(argument USING utf8mb4) FROM mysql.general_log;\n");
    const entries = rows.map((row) => row.split("\t"));
    const name = new URL(url).pathname.slice(1);
    const threads = entries.filter(([, kind, text]) => kind === "Connect" && text.includes(` on ${name} `)).map(([id]) => id);
    return entries.filter(([id, kind]) => threads.includes(id) && kind !== "Close stmt").map(([id, kind, text]) => {
        const number = threads.indexOf(id) + 1;
        if (kind === "Connect") return `${number} connect`;
        return kind === "Quit" ? `${number} disconnect` : `${number} ${kind.toLowerCase()} ${text}`;
    });
}

test("bootstrap of an empty and of a migrated database", options, async (t) => {
    const url = await emptyDatabase(t);
    const transcript = {};
    for (const database of ["empty", "migrated"]) {
        if (backend === "mysql") {
            const server = await start(t, url, LOG_QUERIES);
            transcript[database] = logOf(server, url);
            await server.stop();
        } else {
            transcript[database] = await connectionsOf(t, url);
        }
        const versions = await admin(`${selectDatabase(url)} SELECT version FROM __diesel_schema_migrations ORDER BY version;\n`);
        assert.deepEqual(versions, migrations.map(({ version }) => version));
    }
    matchesExpected(t, `bootstrap.${backend}`, transcript);
});

const postgresql = { skip: options.skip || (backend !== "postgresql" && "needs PostgreSQL") };

test("log of the bootstrap of a migrated database", postgresql, async (t) => {
    const url = await migratedDatabase(t);
    matchesExpected(t, "bootstrap.postgresql-log", logOf(await start(t, url, LOG_QUERIES), url));
});

test("connections of the migrations and of the pool", options, async (t) => {
    const url = await emptyDatabase(t);
    const init = backend === "mysql" ? "SET SESSION sort_buffer_size = 123456" : "SET application_name = 'synthetic pool'";
    for (const database of ["empty", "migrated"]) {
        const env = { DATABASE_CONN_INIT: init, DATABASE_MIN_CONNS: "2", DATABASE_MAX_CONNS: "2" };
        const entries = await connectionsOf(t, url, env);
        const of = (number) => entries.filter((entry) => entry.startsWith(`${number} `));
        const connects = entries.filter((entry) => entry.endsWith(" connect"));
        assert.deepEqual(connects, ["1 connect", "2 connect", "3 connect"], database);

        // The first migrates, without the configured statement, and is closed before the pool opens any. On PostgreSQL it
        // then converts the credentials, and those have always had that statement.
        const lastMigration = of(1).findLastIndex((entry) => entry.includes("__diesel_schema_migrations"));
        const configured = of(1).flatMap((entry, i) => (entry.includes(init) ? [i] : []));
        assert.ok(lastMigration >= 0, database);
        assert.equal(configured.length, backend === "postgresql" ? 1 : 0, database);
        if (backend === "postgresql") {
            const conversions = of(1).flatMap((entry, i) => (entry.includes('"twofactor"') ? [i] : []));
            assert.ok(configured[0] > lastMigration && configured[0] < Math.min(...conversions), of(1).join("\n"));
        }
        assert.ok(entries.indexOf("1 disconnect") > 0, database);
        assert.ok(entries.indexOf("1 disconnect") < entries.indexOf("2 connect"), database);
        // Each of the pool runs it once, before anything that the server asks
        for (const number of [2, 3]) {
            const own = of(number);
            assert.equal(own.filter((entry) => entry.includes(init)).length, 1, `${database}\n${own.join("\n")}`);
            const setup = own.slice(1, own.findIndex((entry) => entry.includes(init)));
            assert.ok(setup.every((entry) => / SET /.test(entry)), `${database}\n${own.join("\n")}`);
            assert.ok(!own.some((entry) => entry.includes("__diesel_schema_migrations")), database);
        }
    }
});

test("a failed migration ends the start", postgresql, async (t) => {
    const proxy = await PostgresProxy.start(await emptyDatabase(t));
    t.after(() => proxy.stop());
    proxy.interrupt("fail", /^CREATE TABLE IF NOT EXISTS __diesel_schema_migrations/);
    let error;
    const events = await proxy.record(() => start(t, proxy.url, { DB_CONNECTION_RETRIES: "3" }).catch((e) => (error = e)), {
        connections: true,
    });
    assert.match(error?.message, /^The server exited:/);
    assert.match(error.message, /panicked at 'Error running migrations: .*interrupted by the test.*': src\/db\/mod\.rs:\d+\n/);
    assert.doesNotMatch(error.message, /retrying|Job scheduler disabled/);
    assert.equal(events.filter(({ kind }) => kind === "connect").length, 1);
});

test("steps without the config", { skip: options.skip || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN") }, async (t) => {
    const args = ["--ignored", "--exact", "db::tests::bootstrap_of_a_database_server_without_config"];
    // Loading this config would end the process
    const env = { ICON_CACHE_TTL: "not-a-number", DATABASE_URL: "oracle://host/db" };
    const database = { VW_BASELINE_DATABASE_URL: await emptyDatabase(t) };
    const { stdout } = await promisify(execFile)(TEST_BIN, args, { env: { ...process.env, ...env, ...database } });
    assert.match(stdout, /1 passed; 0 failed/);
});

test("pool of a deployment", { skip: postgresql.skip || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN") }, async (t) => {
    const args = ["--ignored", "--exact", "db::tests::pool_of_a_deployment::each_new_connection_is_checked"];
    const env = { ...process.env, VW_BASELINE_DATABASE_URL: await emptyDatabase(t) };
    const { stdout } = await promisify(execFile)(TEST_BIN, args, { env });
    assert.match(stdout, /1 passed; 0 failed/);
});
