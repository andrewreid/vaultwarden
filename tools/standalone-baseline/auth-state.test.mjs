// The contract of the store for the state that an authentication keeps between its steps, on each database server. The
// unit tests of the same build check it, as this is what no client can: two processes that use one challenge at the same
// time. `cargo test` runs it on SQLite. See docs/ha/IAM-03-authentication-state-store.md.
//
// It has a database of its own, as it leaves pending second factors behind, which the jobs of a server send mails about.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";

import { emptyDatabase } from "./database.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
const TEST_BIN = process.env.VW_BASELINE_TEST_BIN;
const skip = (!DATABASE_URL && "cargo test runs it on SQLite") || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN");

test("the authentication state store", { skip }, async (t) => {
    const folder = mkdtempSync(join(tmpdir(), "vw-baseline-auth-state-"));
    t.after(() => rmSync(folder, { recursive: true, force: true }));
    const { stdout } = await promisify(execFile)(TEST_BIN, ["--ignored", "--exact", "auth::state::tests::sql_store_on_a_database"], {
        cwd: folder,
        timeout: 100_000,
        // No mail is sent, but it has to be possible for the pending second factors to be recorded
        env: { ...process.env, DATABASE_URL: await emptyDatabase(t), DATA_FOLDER: folder, SMTP_HOST: "127.0.0.1", SMTP_FROM: "vaultwarden@baseline.example" },
    });
    assert.match(stdout, /1 passed; 0 failed/);
});
