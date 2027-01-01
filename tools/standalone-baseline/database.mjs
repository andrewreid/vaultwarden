// Reads and changes the database of a server directly, for what no client can do: to give a row an earlier date.

import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

import { until } from "./lib.mjs";

// The command line client of the database, which takes statements on stdin and prints bare values. Set by run.sh.
const CLIENT = process.env.VW_BASELINE_SQL_CLIENT_ARGS
    ? JSON.parse(process.env.VW_BASELINE_SQL_CLIENT_ARGS)
    : process.env.VW_BASELINE_SQL_CLIENT?.split(" ");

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

// Run a check on other connections while an isolated InnoDB session holds a row lock.
export async function withInnoDbRowLock(statement, action, { commit = false } = {}) {
    if (!CLIENT) throw new Error("VW_BASELINE_SQL_CLIENT isn't set, see run.sh");
    const client = spawn(CLIENT[0], [...CLIENT.slice(1), "--unbuffered"], { stdio: ["pipe", "pipe", "pipe"] });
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
        await until("the InnoDB lock holder is ready", () => {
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
import { randomBytes } from "node:crypto";
    }
}

// Inserts a row. Strings are quoted, so they can't contain quotes themselves.
export function insert(server, table, row) {
    const values = Object.values(row).map((value) => (typeof value === "string" ? `'${value}'` : value));
    return sql(server, `INSERT INTO ${table} (${Object.keys(row).join(", ")}) VALUES (${values.join(", ")})`);
}

// A date as all databases take it. They compare it with what the server writes, which has more decimals.
export const timestamp = (time) => new Date(time).toISOString().slice(0, -1).replace("T", " ");
