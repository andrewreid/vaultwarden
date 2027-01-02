import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { writeFileSync, unlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { connect, createServer } from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { appleService, fixtureEnv, manifest, override, playwright } from "./database-service.mjs";

const loopback = "127.0.0.1";

export function selectRuntime({ env = process.env, platform = process.platform, checkApple = requireApple } = {}) {
    const runtime = env.VW_CONTAINER_RUNTIME ?? (platform === "darwin" ? "apple" : "docker");
    if (runtime === "apple") checkApple(env);
    else if (runtime !== "docker") throw new Error("VW_CONTAINER_RUNTIME must be docker or apple");
    return runtime;
}

function requireApple(env) {
    const result = spawnSync("container", ["system", "status", "--format", "json"], { env, timeout: 2_000, killSignal: "SIGKILL", encoding: "utf8" });
    const fail = (reason) => { throw new Error(`Apple container: ${reason}. Set VW_CONTAINER_RUNTIME=docker to use Docker explicitly.`); };
    if (result.error?.code === "ENOENT") fail("container CLI is missing from PATH");
    if (result.error?.code === "ETIMEDOUT") fail("system status timed out after 2 seconds");
    if (result.error || result.status !== 0) {
        fail(result.error?.message || result.stderr.trim() || `system status exited with ${result.signal ?? result.status}`);
    }
    let status;
    try {
        ({ status } = JSON.parse(result.stdout));
    } catch {
        fail("system status did not return valid JSON");
    }
    if (status !== "running") fail(`system status is ${status ?? "unknown"}. Run container system start`);
}

export async function withReadinessLogs(ready, logs, signal) {
    try {
        return await ready();
    } catch (error) {
        if (!signal?.aborted) {
            try {
                const output = await logs();
                if (output) console.error(output);
            } catch (logError) {
                console.error(`Could not read database container logs: ${logError.stderr?.trim() || logError.message}`);
            }
        }
        throw error;
    }
}

export function killGroup(pid) {
    try {
        if (pid) process.kill(-pid, "SIGKILL");
    } catch (error) {
        if (error.code !== "ESRCH") throw error;
    }
}

export function detached(executable, args, options) {
    const child = spawn(executable, args, { ...options, detached: true });
    const result = new Promise((resolve, reject) => {
        child.once("error", reject);
        child.once("close", (code, signal) => resolve({ code, signal }));
    });
    return { child, result, kill: () => killGroup(child.pid) };
}

async function freePort() {
    const server = createServer();
    await new Promise((resolve, reject) => server.once("error", reject).listen(0, loopback, resolve));
    const { port } = server.address();
    await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
    return port;
}

export function tcpReady(port, postgres) {
    return new Promise((resolve) => {
        const socket = connect(port, loopback);
        const finish = (ready) => { socket.destroy(); resolve(ready); };
        if (postgres) {
            // PostgreSQL replies S or N to an SSLRequest before authentication.
            const request = Buffer.alloc(8);
            request.writeInt32BE(request.length);
            request.writeInt32BE(80877103, 4);
            socket.once("connect", () => socket.write(request));
        }
        // MySQL and MariaDB send a greeting first. The Apple forwarder accepts connections even
        // when the guest port is closed, so require a response through the published port.
        socket.once("data", (data) => {
            const reply = data.toString("ascii", 0, 1);
            finish(!postgres || reply === "S" || reply === "N");
        });
        socket.once("close", () => finish(false));
        socket.once("error", () => finish(false));
        socket.setTimeout(750, () => finish(false));
    });
}

async function poll(description, check, timeout, signal) {
    const end = performance.now() + timeout;
    do {
        signal?.throwIfAborted();
        const result = await check();
        if (result) return result;
        await delay(200, undefined, { signal });
    } while (performance.now() < end);
    throw new Error(`Timed out waiting for ${description}`);
}

export function appleCreateArgs(project, service, hostPort, env = process.env) {
    return ["--name", project, "--cpus", env.VW_CONTAINER_CPUS ?? "2", "--memory", env.VW_CONTAINER_MEMORY ?? "2G",
        "--publish", `${loopback}:${hostPort}:${service.port}`,
        ...service.environment.flatMap(([key, value]) => ["--env", `${key}=${value}`]), service.image,
        ...(env.VW_BASELINE_INNODB_STATEMENT === "1" && service.port === 3306
            ? ["--log-bin", "--binlog-format=STATEMENT"] : [])];
}

export function createDatabase(runtime, project, database, { fault = false, diagnostic = () => {}, extraPorts = [] } = {}) {
    assert.ok(extraPorts.every((port) => Number.isInteger(port) && port > 0 && port <= 65535));
    const env = { ...process.env };
    const executable = runtime === "docker" ? "docker" : "container";
    const startupTimeout = 120_000;
    const service = database.service;
    // A pair shares the resource-bounded lab container, but each postmaster must survive the other's crash.
    const pairCommand = ["sh", "-c", "docker-entrypoint.sh postgres & wait; sleep infinity"];

    async function command(args, { timeout = 15_000, cancel, stderr = false, stdout = false } = {}) {
        const task = detached(executable, args, { env, stdio: ["ignore", stdout ? "inherit" : "pipe", stderr ? "inherit" : "pipe"] });
        let output = "";
        let errorOutput = "";
        task.child.stdout?.setEncoding("utf8").on("data", (chunk) => { output += chunk; });
        task.child.stderr?.setEncoding("utf8").on("data", (chunk) => { errorOutput += chunk; });
        let cancellation;
        // Give a mutating startup request time to settle when the supervisor is interrupted.
        const onCancel = () => { cancellation = setTimeout(task.kill, 30_000); };
        if (cancel?.aborted) onCancel();
        cancel?.addEventListener("abort", onCancel, { once: true });
        const timer = timeout && setTimeout(task.kill, timeout);
        try {
            const { code, signal } = await task.result;
            if (code !== 0) {
                throw Object.assign(new Error(`${executable} ${args[0]} failed with ${signal ?? code}`), {
                    code, killed: signal === "SIGKILL", stderr: errorOutput,
                });
            }
            return output.trim();
        } finally {
            clearTimeout(timer);
            clearTimeout(cancellation);
            cancel?.removeEventListener("abort", onCancel);
        }
    }

    const retryDiagnostic = (error) => diagnostic("postgres-cleanup-retry", { error: error.message });
    const retryCleanup = (description, check) => poll(description, async () => {
        try {
            return await check();
        } catch (error) {
            retryDiagnostic(error);
            return false;
        }
    }, 15_000);

    if (runtime === "docker") {
        if (!env.DOCKER_HOST && !env.DOCKER_CONTEXT) {
            const context = spawnSync("docker", ["context", "show"], { env, encoding: "utf8" });
            if (context.status !== 0) throw context.error ?? new Error(context.stderr.trim() || "Docker context lookup failed");
            env.DOCKER_CONTEXT = context.stdout.trim();
            // The baseline fixtures invoke their own Docker SQL clients.
            if (!fault) process.env.DOCKER_CONTEXT = env.DOCKER_CONTEXT;
        }
        const statementFile = env.VW_BASELINE_INNODB_STATEMENT === "1" && database.port === 3306
            ? join(tmpdir(), `${project}-statement.yml`) : undefined;
        if (statementFile) writeFileSync(statementFile, `services:
  ${service}:
    command: ["--log-bin", "--binlog-format=STATEMENT"]
`);
        const portsFile = extraPorts.length ? join(tmpdir(), `${project}-ports.yml`) : undefined;
        if (portsFile) writeFileSync(portsFile, `services:\n  ${service}:\n    cpus: 2\n    mem_limit: 1536M\n    command: ${JSON.stringify(pairCommand)}\n    ports: !override ${JSON.stringify(
            [database.port, ...extraPorts].map((port) => `127.0.0.1::${port}`))}\n`);
        const compose = (args, options) => command(["compose", "--project-name", project, "--project-directory", playwright,
            "--file", manifest, "--file", override, ...(statementFile ? ["--file", statementFile] : []),
            ...(portsFile ? ["--file", portsFile] : []), "--env-file", fixtureEnv, "--profile", "playwright", ...args], options);
        const resources = () => Promise.all([["ps", "-aq"], ["network", "ls", "-q"], ["volume", "ls", "-q"]].map((args) =>
            command([...args, "--filter", `label=com.docker.compose.project=${project}`], { timeout: 5_000 })));
        const logs = () => compose(["logs", "--no-color", "--tail", "100", service], { timeout: 5_000 });
        return {
            dockerContext: env.DOCKER_CONTEXT,
            start(cancel) {
                const up = () => compose(["up", "--detach", ...(fault ? [] : ["--wait"]), service],
                    { timeout: fault ? startupTimeout : 0, cancel, stderr: !fault, stdout: !fault });
                return withReadinessLogs(up, logs, cancel);
            },
            logs,
            address: () => compose(["port", service, String(database.port)]),
            addressFor: (port) => compose(["port", service, String(port)]),
            sqlClient: async () => ["docker", "exec", "--interactive", await compose(["ps", "--quiet", service])],
            exec: (envArgs, args, timeout) => compose(["exec", "-T", ...envArgs, service, ...args], { timeout }),
            stop: () => compose(["stop", "--timeout", "5", service]),
            kill: () => compose(["kill", "--signal", "SIGKILL", service]),
            restart: () => compose(["start", service]),
            pause: () => compose(["pause", service]),
            resume: () => compose(["unpause", service]),
            async exitCode() {
                const id = await compose(["ps", "--all", "--quiet", service]);
                const state = await command(["inspect", "--format", "{{.State.Status}} {{.State.ExitCode}}", id], { timeout: 8_000 });
                assert.match(state, /^exited \d+$/);
                return Number(state.split(" ")[1]);
            },
            async close() {
                if (!fault) {
                    try {
                        await compose(["down", "--volumes"], { timeout: 30_000, stderr: true, stdout: true });
                        if (statementFile) unlinkSync(statementFile);
                        if (portsFile) unlinkSync(portsFile);
                        return;
                    } catch (error) {
                        console.error(`${error.message}; retrying project cleanup`);
                    }
                }
                await retryCleanup(`Compose project ${project} to have no resources`, async () => {
                    try {
                        await compose(["down", "--timeout", "5", "--volumes", "--remove-orphans"], { timeout: 8_000 });
                    } catch (error) {
                        retryDiagnostic(error);
                    }
                    return (await resources()).every((result) => result === "");
                });
                if (statementFile) unlinkSync(statementFile);
                if (portsFile) unlinkSync(portsFile);
            },
            resources,
        };
    }

    let port;
    const extraPublished = new Map();
    let attached;
    let result;
    const inspect = async () => JSON.parse(await command(["inspect", project], { timeout: 2_000 }))[0].status.state;
    const resources = async () => JSON.parse(await command(["ls", "--all", "--format", "json"], { timeout: 5_000 }))
        .filter(({ id }) => id === project).map(({ id }) => id);
    const remove = async () => {
        await retryCleanup(`Apple container ${project} to be removed`, async () => {
            if (!(await resources()).length) return true;
            await command(["rm", "--force", project], { timeout: 8_000 }).catch(retryDiagnostic);
            return !(await resources()).length;
        });
    };

    const startAttached = async () => {
        result = undefined;
        let errorOutput = "";
        attached = detached("container", ["start", "--attach", project], { env, stdio: ["ignore", "ignore", "pipe"] });
        attached.child.stderr.setEncoding("utf8").on("data", (chunk) => { errorOutput = (errorOutput + chunk).slice(-8192); });
        void attached.result.then((exit) => { result = { ...exit, stderr: errorOutput }; },
            (error) => { result = { stderr: error.message }; });
        await poll("Apple PostgreSQL container to start", async () => {
            if (result) {
                if (result.signal) throw new Error(`Attached Apple start client was killed by ${result.signal}`);
                throw Object.assign(new Error(`container start failed: ${result.stderr || result.code}`), result);
            }
            return await inspect() === "running";
        }, startupTimeout);
    };

    const exec = (envArgs, args, timeout) => command(["exec", ...envArgs, project, ...args], { timeout });
    const logs = () => command(["logs", "--tail", "100", project], { timeout: 5_000 });
    const signalInit = (signal) => command(["kill", "--signal", signal, project]);
    const signalProcesses = (signal) => exec([], ["sh", "-c", `kill -${signal} -1`]);
    return {
        async start(cancel) {
            const config = appleService(database);
            for (let attempt = 0; ; attempt++) {
                cancel?.throwIfAborted();
                port = await freePort();
                const args = appleCreateArgs(project, config, port, env);
                if (extraPorts.length) args.push(...pairCommand);
                for (const guest of extraPorts) {
                    const published = await freePort();
                    extraPublished.set(guest, published);
                    args.unshift("--publish", `${loopback}:${published}:${guest}`);
                }
                try {
                    if (fault) {
                        await command(["create", ...args], { timeout: startupTimeout, cancel });
                        cancel?.throwIfAborted();
                        await startAttached();
                    } else {
                        await command(["run", "--detach", ...args], { timeout: startupTimeout, cancel });
                    }
                    break;
                } catch (error) {
                    if (attempt >= 4 || !/address already in use/i.test(error.stderr ?? "")) throw error;
                    await remove();
                }
            }
            await withReadinessLogs(() => poll(`${service} health check and TCP listener`, async () => {
                try {
                    await exec([], config.command, 2_000);
                    return await tcpReady(port, database.prefix === "POSTGRES");
                } catch {
                    return false;
                }
            }, 45_000, cancel), logs, cancel);
        },
        logs,
        address: () => `${loopback}:${port}`,
        addressFor: (guest) => `${loopback}:${guest === database.port ? port : extraPublished.get(guest)}`,
        sqlClient: () => ["container", "exec", "--interactive", project],
        exec,
        stop: () => command(["stop", "--time", "5", project]),
        kill: () => signalInit("KILL"),
        restart: startAttached,
        async pause() {
            // Stop the postmaster before freezing its workers, so it cannot accept or fork another one.
            await signalInit("STOP");
            await signalProcesses("STOP");
        },
        async resume() {
            await signalProcesses("CONT");
            await signalInit("CONT");
        },
        async exitCode() {
            const exit = await poll("the attached Apple start client to exit", () => result, 8_000);
            if (exit.signal) throw new Error(`Attached Apple start client was killed by ${exit.signal}`);
            assert.equal(typeof exit.code, "number", exit.stderr);
            assert.equal(await inspect(), "stopped");
            return exit.code;
        },
        async close() {
            try {
                await remove();
            } finally {
                if (attached) {
                    attached.kill();
                    await attached.result.catch(() => {});
                }
            }
        },
        resources,
    };
}
