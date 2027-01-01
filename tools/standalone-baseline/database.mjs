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
const CLIENT = process.env.VW_BASELINE_SQL_CLIENT?.split(" ");
// The same client, as a user that can create databases. Set by run.sh.
const ADMIN = process.env.VW_BASELINE_SQL_ADMIN?.split(" ");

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
    if (!CLIENT) throw new Error("VW_BASELINE_SQL_CLIENT isn't set, see run.sh");
    const output = await new Promise((resolve, reject) => {
        const child = execFile(CLIENT[0], CLIENT.slice(1), { timeout: 15_000 }, (error, stdout) => (error ? reject(error) : resolve(stdout)));
        child.stdin.end(`${statement};\n`);
    });
    return output.split("\n").filter(Boolean);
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
