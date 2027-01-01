// A delayed startup client creates the resource after the interrupt. Teardown must wait for it on either runtime.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { until } from "../lib.mjs";

const fake = `#!${process.execPath}
const { appendFileSync, existsSync, rmSync, writeFileSync } = require("node:fs");
const { join } = require("node:path");
const directory = process.env.RUNTIME_TEST_DIRECTORY;
const path = (file) => join(directory, file);
const args = process.argv.slice(2);
const log = (entry) => appendFileSync(path("trace"), entry + "\\n");
if (args.includes("up") || args[0] === "run") {
    writeFileSync(path("pid"), String(process.pid));
    const timer = setInterval(() => {
        if (!existsSync(path("go"))) return;
        clearInterval(timer);
        const nameOption = args[0] === "run" ? "--name" : "--project-name";
        writeFileSync(path("resource"), args[args.indexOf(nameOption) + 1]);
        log("created");
    }, 20);
} else if (args[0] === "ls") {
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
                const child = spawn(join(import.meta.dirname, "../run.sh"), ["postgresql"], {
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
