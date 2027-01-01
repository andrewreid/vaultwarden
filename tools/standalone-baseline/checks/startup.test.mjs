// A delayed startup client creates the resource after the interrupt. Teardown must wait for it on either runtime.
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { until } from "../lib.mjs";

const exec = promisify(execFile);
const run = join(import.meta.dirname, "../run.sh");

const fake = `#!${process.execPath}
const { appendFileSync, existsSync, rmSync, writeFileSync } = require("node:fs");
const { join } = require("node:path");
const directory = process.env.RUNTIME_TEST_DIRECTORY;
const path = (file) => join(directory, file);
const args = process.argv.slice(2);
const log = (entry) => appendFileSync(path("trace"), entry + "\\n");
if (args[0] === "system") {
    console.log(JSON.stringify({ status: process.env.RUNTIME_TEST_SYSTEM ?? "running" }));
} else if (args.includes("up") || args[0] === "run") {
    if (process.env.RUNTIME_TEST_FAIL) process.exit(23);
    writeFileSync(path("pid"), String(process.pid));
    const timer = setInterval(() => {
        if (!existsSync(path("go"))) return;
        clearInterval(timer);
        const nameOption = args[0] === "run" ? "--name" : "--project-name";
        writeFileSync(path("resource"), args[args.indexOf(nameOption) + 1]);
        log("created");
    }, 20);
} else if (args[0] === "ls") {
    if (!existsSync(path("listing-failed"))) {
        writeFileSync(path("listing-failed"), "");
        process.exit(12);
    }
    console.log(JSON.stringify(existsSync(path("resource")) ? [{ id: require("node:fs").readFileSync(path("resource"), "utf8") }] : []));
} else if (args.includes("down") || args[0] === "rm") {
    if (existsSync(path("resource"))) log("removed");
    rmSync(path("resource"), { force: true });
} else {
    throw new Error("unexpected runtime operation " + args);
}
`;

for (const runtime of ["docker", "apple"]) {
    for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143], ["SIGHUP", 129]]) {
        for (const target of ["supervisor", "process group"]) {
            test(`${runtime}: ${signal} to ${target} during database startup`, { timeout: 10_000 }, async () => {
                const directory = mkdtempSync(join(tmpdir(), "vw-baseline-probe-"));
                const tmp = join(directory, "tmp");
                mkdirSync(tmp);
                const executable = join(directory, runtime === "docker" ? "docker" : "container");
                writeFileSync(executable, fake, { mode: 0o755 });
                const child = spawn(run, ["postgresql"], {
                    detached: true, stdio: ["ignore", "ignore", "pipe"],
                    env: { ...process.env, PATH: `${directory}:${process.env.PATH}`, TMPDIR: tmp,
                        VW_BASELINE_URL: "", VW_BASELINE_BIN: "/unused", VW_BASELINE_DEADLINE_SECONDS: "15",
                        VW_CONTAINER_RUNTIME: runtime, DOCKER_CONTEXT: "stub", RUNTIME_TEST_DIRECTORY: directory },
                });
                const exited = new Promise((resolve, reject) => {
                    child.once("error", reject);
                    child.once("close", (code, signal) => resolve([code, signal]));
                });
                let stderr = "";
                child.stderr.setEncoding("utf8").on("data", (data) => { stderr += data; });
                try {
                    const pidFile = join(directory, "pid");
                    await until("the startup command is in flight", () => existsSync(pidFile), 5_000);
                    const startupPid = Number(readFileSync(pidFile, "utf8"));
                    process.kill(target === "supervisor" ? child.pid : -child.pid, signal);
                    await delay(100);
                    writeFileSync(join(directory, "go"), "");
                    assert.deepEqual(await exited, [code, null], stderr);
                    assert.equal(readFileSync(join(directory, "trace"), "utf8"), "created\nremoved\n");
                    assert.throws(() => process.kill(startupPid, 0), { code: "ESRCH" });
                    assert.ok(!existsSync(join(directory, "resource")));
                    assert.deepEqual(readdirSync(tmp), []);
                } finally {
                    writeFileSync(join(directory, "go"), "");
                    if (child.exitCode === null && child.signalCode === null) child.kill("SIGTERM");
                    await exited;
                    rmSync(directory, { recursive: true, force: true });
                }
            });
        }
    }
}

test("Apple runtime reports a stopped system and propagates a nonzero database startup exit", async (t) => {
    const directory = mkdtempSync(join(tmpdir(), "vw-cli-failure-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    writeFileSync(join(directory, "container"), fake, { mode: 0o755 });
    const env = { ...process.env, PATH: `${directory}:${process.env.PATH}`, TMPDIR: directory,
        VW_BASELINE_URL: "", VW_BASELINE_BIN: "/unused", VW_CONTAINER_RUNTIME: "apple",
        RUNTIME_TEST_FAIL: "1", RUNTIME_TEST_DIRECTORY: directory };
    for (const [status, code] of [["stopped", 2], ["running", 23]]) {
        await assert.rejects(exec(run, ["postgresql"], { env: { ...env, RUNTIME_TEST_SYSTEM: status }, timeout: 5_000 }),
            (error) => error.code === code && (status !== "stopped" || error.stderr.includes("system status is stopped")));
    }
    assert.deepEqual(readdirSync(directory).sort(), ["container", "listing-failed"]);
});

for (const [fixture, code] of [["throw new Error('fixture failed');", 1], ["setInterval(() => {}, 100);", 124]]) {
    test(`baseline preserves runner exit ${code}`, async (t) => {
        const directory = mkdtempSync(join(tmpdir(), "vw-runner-exit-"));
        t.after(() => rmSync(directory, { recursive: true, force: true }));
        for (const file of ["baseline.mjs", "container-runtime.mjs", "database-service.mjs"]) {
            copyFileSync(join(import.meta.dirname, "..", file), join(directory, file));
        }
        writeFileSync(join(directory, "probe.test.mjs"), fixture);
        const env = { ...process.env, TMPDIR: directory, VW_BASELINE_BIN: "/unused", VW_BASELINE_URL: "",
            VW_BASELINE_FILE_STORAGE: "", VW_BASELINE_DEADLINE_SECONDS: code === 124 ? "1" : "10" };
        delete env.NODE_TEST_CONTEXT;
        const { stdout, stderr, code: failure } = await exec(process.execPath, [join(directory, "baseline.mjs"), "sqlite"], {
            env, timeout: 5_000,
        }).catch((error) => error);
        assert.equal(failure, code, stdout + stderr);
        if (code === 124) assert.match(stderr, /did not finish within 1 seconds/);
        else assert.match(stdout, /fixture failed/);
        assert.ok(readdirSync(directory).every((file) => !file.startsWith("vw-baseline-run-")));
    });
}
