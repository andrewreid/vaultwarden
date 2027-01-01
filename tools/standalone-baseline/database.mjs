// Reads and changes the database of a server directly, for what no client can do: to give a row an earlier date.

import { execFile } from "node:child_process";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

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
