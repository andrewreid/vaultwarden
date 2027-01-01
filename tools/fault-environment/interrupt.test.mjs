// Exercise terminal process-group signals while the runtime starts an isolated database.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { test } from "node:test";
import { until } from "../standalone-baseline/lib.mjs";

import { createDatabase, selectRuntime } from "../standalone-baseline/container-runtime.mjs";
import { databases } from "../standalone-baseline/database-service.mjs";

test("terminal interrupts during database startup remove the whole project", { timeout: 120_000 }, async () => {
    assert.ok(process.env.VW_BASELINE_BIN, "reuse the binary for the database interrupt test");
    async function interrupt(offset, repeat) {
        const root = mkdtempSync(join(process.env.VW_FAULT_EVIDENCE_DIR ?? tmpdir(), "vw-interrupt-"));
        const child = spawn(join(import.meta.dirname, "run.sh"), [], {
            detached: true,
            env: { ...process.env, VW_FAULT_EVIDENCE_DIR: root },
            stdio: ["ignore", "ignore", "pipe"],
        });
        let stderr = "";
        child.stderr.on("data", (chunk) => { stderr += chunk; });
        const exited = once(child, "exit");
        const signal = () => {
            if (child.exitCode === null && child.signalCode === null) process.kill(-child.pid, "SIGINT");
        };
        try {
            const project = await until("database startup is dispatched", () => {
                const evidence = readdirSync(root)[0];
                if (!evidence) return false;
                try {
                    const rows = readFileSync(join(root, evidence, "timeline.ndjson"), "utf8").trimEnd().split("\n").map(JSON.parse);
                    return rows.some(({ event }) => ["postgres-startup", "postgres-compose-up"].includes(event)) && rows[0].project;
                } catch (error) {
                    // A parallel append may be incomplete on this observation.
                    if (error.code === "ENOENT" || error instanceof SyntaxError) return false;
                    throw error;
                }
            }, 15_000);
            if (offset) await delay(offset);
            signal();
            if (repeat) signal();
            await until("the interrupted runner exits", () => child.exitCode !== null || child.signalCode !== null, 60_000);
            const [code] = await exited;
            assert.equal(code, 130, stderr);
            const db = createDatabase(selectRuntime(), project, databases.postgresql, { fault: true });
            const found = await db.resources();
            assert.ok(found.every((result) => result === ""), JSON.stringify(found));
        } finally {
            signal();
            await exited;
            rmSync(root, { recursive: true, force: true });
        }
    }

    for (const offset of [0, 25, 50, 110]) {
        await Promise.all([interrupt(offset, true), interrupt(offset, false), interrupt(offset, false)]);
    }
});
