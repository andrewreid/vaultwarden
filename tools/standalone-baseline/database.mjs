// Reads and changes the database of a server directly, for what no client can do: to give a row an earlier date. Also
// creates databases, for the tests that can't share the one of the other fixtures.

import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { connect } from "node:net";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

import { until } from "./lib.mjs";

// The command line client of the database, which takes statements on stdin and prints bare values. Set by run.sh.
const command = (name) => process.env[`${name}_ARGS`] ? JSON.parse(process.env[`${name}_ARGS`]) : process.env[name]?.split(" ");
const CLIENT = command("VW_BASELINE_SQL_CLIENT");
// The same client, as a user that can create databases. Set by run.sh.
const ADMIN = command("VW_BASELINE_SQL_ADMIN");

// Runs one statement and returns the first column of its rows, as strings. The values have to be trusted.
export async function sql(server, statement) {
    if (!process.env.VW_BASELINE_DATABASE_URL) {
        const database = new DatabaseSync(join(server.dataFolder, "db.sqlite3"), { timeout: 5_000 });
        try {
            return database.prepare(statement).all().map((row) => String(Object.values(row)[0]));
        } finally {
            database.close();
        }
    }
    return query(CLIENT, statement);
}

async function query(client, statement) {
    if (!client) throw new Error("No SQL client is configured for the fixture database");
    const output = await new Promise((resolve, reject) => {
        const child = execFile(client[0], client.slice(1), { timeout: 15_000 }, (error, stdout) => (error ? reject(error) : resolve(stdout)));
        child.stdin.end(`${statement};\n`);
    });
    return output.split("\n").filter(Boolean);
}

// Run a check on other connections while an isolated session of the database server holds a row lock.
export async function withRowLock(statement, action, { commit = false } = {}) {
    if (!CLIENT) throw new Error("VW_BASELINE_SQL_CLIENT isn't set, see run.sh");
    const unbuffered = process.env.VW_BASELINE_DATABASE_URL.startsWith("mysql:") ? ["--unbuffered"] : [];
    const client = spawn(CLIENT[0], [...CLIENT.slice(1), ...unbuffered], { stdio: ["pipe", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    client.stdout.on("data", (data) => { stdout += data; });
    client.stderr.on("data", (data) => { stderr += data; });
    client.on("error", (error) => { stderr += error; });
    client.stdin.on("error", (error) => { stderr += error; });
    const closed = new Promise((resolve) => client.once("close", resolve));
    let completed = false;
    try {
        client.stdin.write(`START TRANSACTION;\n${statement};\nSELECT 'lock acquired';\n`);
        await until("the lock holder is ready", () => {
            if (stderr && (client.exitCode !== null || client.pid === undefined)) throw new Error(stderr);
            return stdout.includes("lock acquired\n");
        }, 5_000);
        const result = await action();
        completed = true;
        return result;
    } finally {
        client.stdin.end(completed && commit ? "COMMIT;\n" : "ROLLBACK;\n");
        const timer = setTimeout(() => client.kill("SIGKILL"), 5_000);
        const code = await closed.finally(() => clearTimeout(timer));
        if (completed) assert.equal(code, 0, stderr);
    }
}

// The baseline owns the server and all schemas. Give these fixtures a separate schema so its
// character set stays local to their migrations and requests.
export async function withLatin1Mysql(body) {
    const url = new URL(process.env.VW_BASELINE_DATABASE_URL);
    if (url.protocol !== "mysql:" || !/^[a-zA-Z0-9_]+$/.test(url.username)) throw new Error("Expected MySQL fixture URL");
    const name = `iam04_latin1_${randomBytes(6).toString("hex")}`;
    const admin = JSON.parse(process.env.VW_BASELINE_SQL_ADMIN_ARGS);
    await query(admin, `CREATE DATABASE ${name} CHARACTER SET latin1 COLLATE latin1_swedish_ci`);
    try {
        await query(admin, `GRANT ALL ON ${name}.* TO '${url.username}'@'%'`);
        url.pathname = `/${name}`;
        return await body(url.href, (statement) => query(CLIENT, `USE ${name}; ${statement}`));
    } finally {
        await query(admin, `DROP DATABASE ${name}`);
        await query(admin, `REVOKE ALL ON ${name}.* FROM '${url.username}'@'%'`);
    }
}

// Inserts a row. Strings are quoted, so they can't contain quotes themselves.
export function insert(server, table, row) {
    const values = Object.values(row).map((value) => (typeof value === "string" ? `'${value}'` : value));
    return sql(server, `INSERT INTO ${table} (${Object.keys(row).join(", ")}) VALUES (${values.join(", ")})`);
}

// A date as all databases take it. They compare it with what the server writes, which has more decimals.
export const timestamp = (time) => new Date(time).toISOString().slice(0, -1).replace("T", " ");

// Runs statements as an administrator and returns the lines that they print
export async function admin(statements) {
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

// A container counts as healthy while it still sets its database up, which it does without listening on its port. The
// server and the unit tests try again, but the client would reach the one that is about to stop.
const answers = (url) => until("the database answers", () => new Promise((resolve) => {
    const socket = connect(Number(url.port), url.hostname);
    // MySQL speaks first, PostgreSQL answers whether it takes TLS
    if (url.protocol === "postgresql:") socket.write(Buffer.from([0, 0, 0, 8, 4, 210, 22, 47]));
    socket.setTimeout(1_000, () => socket.destroy());
    socket.once("data", () => {
        resolve(true);
        socket.destroy();
    });
    socket.once("error", () => {});
    socket.once("close", () => resolve(false));
}), 60_000);

// Creates an empty database for one test, and returns its URL
export async function emptyDatabase(t) {
    const url = new URL(process.env.VW_BASELINE_DATABASE_URL);
    await answers(url);
    const name = `baseline_${randomBytes(6).toString("hex")}`;
    url.pathname = `/${name}`;
    const [grant, force] = url.protocol === "mysql:" ? [`GRANT ALL ON ${name}.* TO '${url.username}'@'%';`, ""] : ["", " WITH (FORCE)"];
    await admin(`CREATE DATABASE ${name};\n${grant}\n`);
    t.after(() => admin(`DROP DATABASE ${name}${force};\n`));
    return url.href;
}
