// What a server sends to PostgreSQL, MySQL or MariaDB from its start until it is ready, on an empty and on a migrated
// database. With SQLite, tests/database_bootstrap.rs checks the same. See docs/ha/DB-02-database-bootstrap.md.
//
// The name puts this file before all others, as Node.js sorts them: the database is still empty then.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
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
function logOf(server) {
    const log = server.log.split("-/\n\n")[1].split("\n");
    const entries = log.slice(0, 1 + log.findIndex((line) => line.includes("Rocket has launched"))).map((line) =>
        line.replace(/^\[[\d :.-]+\]/, "")
            // One that takes a second or more has another level
            .replace(/\[(?:DEBUG|INFO|WARN)\] (?:SLOW )?QUERY \[[^\]]+\]/, "[DEBUG] QUERY")
            .replaceAll(DATABASE_URL, "<url>")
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
    const description = "read search_path, BEGIN, its up.sql, restore search_path, the INSERT of its version, COMMIT, " +
        "restore search_path";
    return foldMigrations(sent, description, ({ sql }, first) => [
        "1 execute SELECT current_setting('search_path')",
        "1 execute BEGIN",
        `1 execute ${sql}`,
        restoreSearchPath,
        ...(first ? [`1 prepare ${insert}`] : []),
        `1 execute ${insert}`,
        "1 execute COMMIT",
        restoreSearchPath,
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

async function start(t, env) {
    const server = await Server.start({ ...ENV, ...env });
    t.after(() => server.stop());
    return server;
}

test("bootstrap of an empty and of a migrated database", options, async (t) => {
    const transcript = {};
    for (const database of ["empty", "migrated"]) {
        if (backend === "mysql") {
            const server = await start(t, LOG_QUERIES);
            transcript[database] = logOf(server);
            await server.terminate();
            continue;
        }
        const proxy = await PostgresProxy.start(DATABASE_URL);
        t.after(() => proxy.stop());
        const env = { ...ENV, DATABASE_URL: proxy.url };
        let server;
        const events = await proxy.record(async () => (server = await Server.start(env)), { connections: true });
        try {
            transcript[database] = messagesOf(events);
            const versions = await proxy.query("SELECT version FROM __diesel_schema_migrations ORDER BY version");
            assert.deepEqual(versions.flat(), migrations.map(({ version }) => version));
        } finally {
            await server.stop();
        }
    }
    matchesExpected(t, `bootstrap.${backend}`, transcript);
});

const postgresql = { skip: options.skip || (backend !== "postgresql" && "needs PostgreSQL") };

test("log of the bootstrap of a migrated database", postgresql, async (t) => {
    matchesExpected(t, "bootstrap.postgresql-log", logOf(await start(t, LOG_QUERIES)));
});

test("a failed migration ends the start", postgresql, async (t) => {
    const proxy = await PostgresProxy.start(DATABASE_URL);
    t.after(() => proxy.stop());
    proxy.interrupt("fail", /^CREATE TABLE IF NOT EXISTS __diesel_schema_migrations/);
    const env = { ...ENV, DATABASE_URL: proxy.url, DB_CONNECTION_RETRIES: "3" };
    let error;
    const events = await proxy.record(() => Server.start(env).then((server) => server.stop(), (e) => (error = e)), {
        connections: true,
    });
    assert.match(error?.message, /^The server exited:/);
    assert.match(error.message, /panicked at 'Error running migrations: .*interrupted by the test.*': src\/db\/mod\.rs:\d+\n/);
    assert.doesNotMatch(error.message, /retrying|Job scheduler disabled/);
    assert.equal(events.filter(({ kind }) => kind === "connect").length, 1);
});

test("steps without the config", { skip: options.skip || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN") }, async () => {
    const args = ["--ignored", "--exact", "db::tests::bootstrap_of_a_database_server_without_config"];
    // Loading this config would end the process
    const env = { ...process.env, ICON_CACHE_TTL: "not-a-number", DATABASE_URL: "oracle://host/db" };
    const { stdout } = await promisify(execFile)(TEST_BIN, args, { env });
    assert.match(stdout, /1 passed; 0 failed/);
});
