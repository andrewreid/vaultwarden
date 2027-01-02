// Two replicas that forward their notifications through PostgreSQL. No setting of the application selects that transport
// yet (CFG-05), so each replica is the unit-test binary, whose ignored entry point starts a server with it.

import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const replica = "api::notifications::postgres::tests::postgres_bus_lab_replica";
const shellArg = (value) => `'${value.replaceAll("'", "'\\''")}'`;

export const sqlLiteral = (value) => `'${value.replaceAll("'", "''")}'`;
export const event = (frame) => frame[4]?.[0];

export function expectStatus(answer, status) {
    assert.equal(answer.status, status);
    return answer.body;
}

// Collects what `hub` still receives until nothing arrives for `duration` ms
export async function drain(hub, duration = 500) {
    const events = [];
    const deadline = performance.now() + duration;
    while (performance.now() < deadline) {
        try {
            const frame = await hub.next(deadline - performance.now());
            if (frame[0] !== 6) events.push(event(frame));
        } catch (error) {
            if (error.message !== "Timed out waiting until the hub sends a message") throw error;
            break;
        }
    }
    return events;
}

export async function quiet(hub, duration) {
    assert.deepEqual(await drain(hub, duration), [], "unexpected delivery during quiet window");
}

// Starts the lab and stops it with the test. `client` is the client library of the baseline, which reads the binary to
// run from the environment when it is loaded. `settings` are added to those of both replicas.
export async function startBusLab(t, name, settings, options = {}) {
    assert.ok(process.env.VW_BASELINE_TEST_BIN, "set VW_BASELINE_TEST_BIN to the PostgreSQL-feature vaultwarden test binary");
    const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
    const scratch = mkdtempSync(join(tmpdir(), "vw-bus-"));
    const wrapper = join(scratch, "vaultwarden");
    writeFileSync(wrapper, `#!/bin/sh\nexec ${shellArg(bin)} --exact ${options.entrypoint ?? replica} --ignored --nocapture\n`, { mode: 0o700 });
    process.env.VW_BASELINE_BIN = wrapper;
    const { Lab } = await import("./lab.mjs");
    const client = await import("../standalone-baseline/lib.mjs");
    const lab = new Lab({...settings,...(process.env.VW_BUS05_MUTANT && {VW_BUS05_MUTANT:process.env.VW_BUS05_MUTANT})}, options);
    let interrupted = false;
    const interrupt = (code) => {
        if (interrupted) return;
        interrupted = true;
        void lab.close().then(() => process.exit(code), () => process.exit(1));
    };
    const sigint = () => interrupt(130);
    const sigterm = () => interrupt(143);
    process.on("SIGINT", sigint);
    process.on("SIGTERM", sigterm);
    process.once("exit", (code) => {
        rmSync(scratch, { recursive: true, force: true });
        if (!code && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        else process.stderr.write(`${name} evidence at ${lab.evidence}\n`);
    });
    t.after(async () => {
        try { await lab.close(); }
        finally {
            process.off("SIGINT", sigint);
            process.off("SIGTERM", sigterm);
        }
    });
    await lab.start();
    return {
        lab, client, bin, scratch,
        pushEnabled: lab.pushEnabled ?? (process.platform === "linux"),
        // The process ID of the PostgreSQL session that a replica listens or publishes on
        async pid(replica, role) {
            const rows = await lab.db.sql(`SELECT pid FROM pg_stat_activity WHERE application_name = 'vw-${replica}-bus-${role}'`);
            if (!rows) return undefined;
            assert.match(rows, /^\d+$/, `one dedicated ${role} session on ${replica}`);
            return Number(rows);
        },
        // Runs `action` while every NOTIFY waits. Only the publishers use that function: requests and listeners go on.
        async withStalledNotify(action) {
            const definition = await lab.db.sql("SELECT pg_get_functiondef('pg_catalog.pg_notify(text,text)'::regprocedure)");
            await lab.db.sql(`CREATE OR REPLACE FUNCTION pg_catalog.pg_notify(text, text)
                RETURNS void LANGUAGE SQL VOLATILE AS $$ SELECT pg_sleep(10) $$`);
            try {
                return await action();
            } finally {
                await lab.db.sql(definition);
                // Only the sessions that still wait. A publisher that recovered meanwhile keeps its own.
                await lab.db.sql(`SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                    WHERE application_name LIKE 'vw-_-bus-publish' AND wait_event = 'PgSleep'`);
            }
        },
    };
}
