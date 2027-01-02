// Run sequentially in this checkout. Temporarily changes only the named production files and restores their exact bytes.
// Keep other edits/builds out of this checkout until it finishes. Needs the same environment as writer-changes.test.mjs.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const exec = promisify(execFile);
const root = resolve(import.meta.dirname, "../..");
const bin = resolve(process.env.VW_BASELINE_TEST_BIN);
const scratch = mkdtempSync(join(tmpdir(), "vw-db07-mutants-"));
const quote = (text) => `'${text.replaceAll("'", "'\\''")}'`;
const wrapper = join(scratch, "replica");
writeFileSync(wrapper, `#!/bin/sh\nexec ${quote(bin)} --exact db::writer::tests::writer_pool_lab_replica --ignored --nocapture\n`, { mode: 0o700 });
process.env.VW_BASELINE_BIN = wrapper;
const { Lab } = await import("./lab.mjs");
const lab = new Lab({ DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "2", JOB_POLL_INTERVAL_MS: "0" });
const files = ["src/db/mod.rs", "src/db/writer.rs"];
const originals = new Map(files.map((file) => [file, readFileSync(join(root, file), "utf8")]));
const restore = () => { for (const [file, source] of originals) writeFileSync(join(root, file), source); };
const checkoutTask = originals.get("src/db/writer.rs").split("        let task = tokio::task::spawn_blocking")[1].split("        let (conn, permit)")[0];
const beforeTask = "        let task = tokio::task::spawn_blocking" + checkoutTask;
const mutants = [
    ["checkout-ping-only", 0, "return writer::verify(conn).map_err(|_| pool_error(&\"the database writer is unavailable\"));", "return conn.ping().map_err(|_| pool_error(&\"the database writer is unavailable\"));"],
    ["current-read-only-ignored", 1, "AND pg_catalog.current_setting('transaction_read_only') = 'off'", "AND true"],
    ["default-read-only-ignored", 1, "AND pg_catalog.current_setting('default_transaction_read_only') = 'off'", "AND true"],
    ["any-role-accepted", 1, "if writer {", "if writer || !writer {"],
    ["writer-refused", 1, "if writer {", "if !writer {"],
    ["new-session-role-unchecked", 0, "        writer::verify(conn).map_err(|_| pool_error(&\"the database writer is unavailable\"))\n", "        Ok(())\n"],
    ["pool-idle-limit-extended", 0, ".min(writer::POOL_IDLE)", ".max(writer::POOL_IDLE)", "lab"],
    ["transaction-body-error-is-400", 0, "result.map_err(Error::auth_storage)", "result", "lab"],
    ["transaction-preflight-removed", 0, "self.run(writer::verify).await.map_err(|_| writer::unavailable())?;", "// preflight removed"],
    ["handle-loses-deployment", 1, "deployment: true,", "deployment: false,"],
    ["outage-is-500", 1, ".with_code(503)", ".with_code(500)"],
    ["ceiling-is-50-seconds", 1, "ACQUIRE_LIMIT: Duration = Duration::from_secs(5)", "ACQUIRE_LIMIT: Duration = Duration::from_secs(50)"],
    ["configured-wait-extended", 1, ".min(ACQUIRE_LIMIT)", ".max(ACQUIRE_LIMIT)", "lab"],
    ["commit-error-is-400", 0, "committed.map_err(Error::auth_storage)?;", "committed?;", "lab"],
    ["deployment-uses-standalone-checkout", 0, "if self.deployment {\n            return self.get_writer().await;", "if !self.deployment {\n            return self.get_writer().await;", "lab"],
    ["ceiling-removed", 1, ".min(ACQUIRE_LIMIT)", "", "checkout"],
    ["separate-queue-deadlines", 1, "timeout_at(deadline, task)", "tokio::time::timeout(duration, task)", "checkout"],
    ["permit-released-early", 1, beforeTask, "        let semaphore = Arc::clone(&self.semaphore);\n        drop(permit);\n" + beforeTask.replace("(conn, permit)", "(conn, semaphore.try_acquire_owned().unwrap())"), "checkout"],
    ["inner-r2d2-unbounded", 1, "pool.get_timeout(remaining)", "pool.get()", "checkout"],
    ["commit-error-swallowed", 0, "committed.map_err(Error::auth_storage)?;", "let _ = committed;", "commit"],
    ["idle-cap-on-standalone", 0, "        } else {\n            idle\n", "        } else {\n            idle.min(writer::POOL_IDLE)\n", "idle"],
    ["idle-limit-twenty-seconds", 1, "POOL_IDLE: Duration = Duration::from_secs(5)", "POOL_IDLE: Duration = Duration::from_secs(20)", "idle"],
    // Expected equivalent on stock PostgreSQL: recovery also forces transaction_read_only. Report survival honestly.
    ["physical-role-ignored", 1, "NOT pg_catalog.pg_is_in_recovery()", "true", "lab"],
];
const env = { ...process.env, CARGO_PROFILE_DEV_DEBUG: "0", CARGO_BUILD_JOBS: "4" };
const build = () => exec("cargo", ["test", "--locked", "--features", "postgresql", "--no-run"], { cwd: root, env, timeout: 180_000, maxBuffer: 4_000_000 });
const unit = async () => {
    for (const name of ["deployment_checkout_has_a_five_second_ceiling", "writer_session_contract"]) {
        await exec(bin, ["--exact", `db::writer::tests::${name}`, "--include-ignored", "--nocapture"], {
            cwd: root, timeout: 30_000, env: { ...env, VW_DB07_DATABASE_URL: `${lab.db.url("mutant")}&sslmode=disable`,
                ENV_FILE: "/dev/null", DATABASE_TIMEOUT: "2", DATABASE_MIN_CONNS: "1", DATABASE_MAX_CONNS: "2" },
        });
    }
};
const selected = mutants.filter(([name]) => !process.env.VW_DB07_MUTANT_FILTER || process.env.VW_DB07_MUTANT_FILTER.split(",").includes(name));
const contract = (kind) => exec(process.execPath, ["--test", "--test-name-pattern=" + ({ checkout: "shared deadline", commit: "COMMIT result", idle: "idle cap" }[kind]),
    "tools/fault-environment/writer-checkout.test.mjs"], { cwd: root, env, timeout: 150_000, maxBuffer: 4_000_000 });
const report = [];
let finished = false;
const interrupt = () => { restore(); void lab.close().finally(() => process.exit(130)); };
process.once("SIGINT", interrupt);
process.once("SIGTERM", interrupt);
try {
    if (selected.some(([, , , , kind]) => !["checkout", "commit", "idle"].includes(kind))) {
        await lab.start();
        await unit(); // A failing baseline is not a mutant kill.
    } else {
        for (const kind of new Set(selected.map(([, , , , kind]) => kind))) await contract(kind);
    }
    for (const [name, index, before, after, kind] of selected) {
        restore();
        const file = files[index];
        const source = originals.get(file);
        assert.equal(source.split(before).length, 2, `${name}: replacement must occur once`);
        writeFileSync(join(root, file), source.replace(before, after));
        let status;
        try { await build(); }
        catch (error) { status = "invalid-build"; writeFileSync(join(scratch, `${name}.log`), error.stderr ?? String(error)); }
        if (!status) {
            try {
                if (kind === "lab") {
                    await exec(process.execPath, ["--test", "--test-name-pattern=DB-07 planned", "tools/fault-environment/writer-changes.test.mjs"],
                        { cwd: root, env: { ...env, VW_DB07_REPETITIONS: "1" }, timeout: 180_000, maxBuffer: 4_000_000 });
                } else if (["checkout", "commit", "idle"].includes(kind)) await contract(kind);
                else await unit();
                status = "survived";
            } catch (error) {
                status = error.killed ? "unverified-timeout" : "killed";
                writeFileSync(join(scratch, `${name}.log`), `${error.stdout ?? ""}\n${error.stderr ?? ""}`);
            }
        }
        report.push({ name, status, killingTest: kind === "lab" ? "DB-07 planned" : ["checkout", "commit", "idle"].includes(kind) ? `writer-checkout / ${kind}` : "writer_session_contract / deployment_checkout_has_a_five_second_ceiling" });
        console.log(JSON.stringify(report.at(-1)));
    }
    finished = true;
} finally {
    restore();
    await build();
    await lab.close();
    process.off("SIGINT", interrupt);
    process.off("SIGTERM", interrupt);
    if (process.env.VW_DB07_MUTANT_REPORT) writeFileSync(process.env.VW_DB07_MUTANT_REPORT, JSON.stringify({ finished, report }, null, 2) + "\n");
    rmSync(scratch, { recursive: true, force: true });
    if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
}
