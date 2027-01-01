import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { connect, createServer } from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { appleService, fixtureEnv, manifest, override, playwright } from "./database-service.mjs";

const loopback = "127.0.0.1";

export function selectRuntime({ env = process.env, platform = process.platform, status = appleStatus } = {}) {
    const requested = env.VW_CONTAINER_RUNTIME;
    if (requested !== undefined) {
        if (requested === "docker" || requested === "apple") return requested;
        throw new Error("VW_CONTAINER_RUNTIME must be docker or apple");
    }
    return platform === "darwin" && status(env) ? "apple" : "docker";
}

function appleStatus(env) {
    const result = spawnSync("container", ["system", "status", "--format", "json"], { env, timeout: 2_000, encoding: "utf8" });
    try {
        return result.status === 0 && JSON.parse(result.stdout).status === "running";
    } catch {
        return false;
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

function tcpReady(port, postgres) {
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
        ...service.environment.flatMap(([key, value]) => ["--env", `${key}=${value}`]), service.image];
}

export function createDatabase(runtime, project, database, { fault = false, diagnostic = () => {} } = {}) {
    const env = { ...process.env };
    const executable = runtime === "docker" ? "docker" : "container";
    const startupTimeout = 120_000;
    const service = database.service;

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

    if (runtime === "docker") {
        if (!env.DOCKER_HOST && !env.DOCKER_CONTEXT) {
            const context = spawnSync("docker", ["context", "show"], { env, encoding: "utf8" });
            if (context.status !== 0) throw context.error ?? new Error(context.stderr.trim() || "Docker context lookup failed");
            env.DOCKER_CONTEXT = context.stdout.trim();
            // The baseline fixtures invoke their own Docker SQL clients.
            if (!fault) process.env.DOCKER_CONTEXT = env.DOCKER_CONTEXT;
        }
        const compose = (args, options) => command(["compose", "--project-name", project, "--project-directory", playwright,
            "--file", manifest, "--file", override, "--env-file", fixtureEnv, "--profile", "playwright", ...args], options);
        const resources = () => Promise.all([["ps", "-aq"], ["network", "ls", "-q"], ["volume", "ls", "-q"]].map((args) =>
            command([...args, "--filter", `label=com.docker.compose.project=${project}`], { timeout: 5_000 })));
        return {
            start: (cancel) => compose(["up", "--detach", ...(fault ? [] : ["--wait"]), service],
                { timeout: fault ? startupTimeout : 0, cancel, stderr: !fault, stdout: !fault }),
            address: () => compose(["port", service, String(database.port)]),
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
                        return;
                    } catch (error) {
                        console.error(`${error.message}; retrying project cleanup`);
                    }
                }
                await poll(`Compose project ${project} to have no resources`, async () => {
                    try {
                        await compose(["down", "--timeout", "5", "--volumes", "--remove-orphans"], { timeout: 8_000 });
                    } catch (error) {
                        diagnostic("postgres-cleanup-retry", { error: error.message });
                    }
                    return (await resources()).every((result) => result === "");
                }, 15_000);
            },
            resources,
        };
    }

    let port;
    let attached;
    let result;
    const inspect = async () => JSON.parse(await command(["inspect", project], { timeout: 2_000 }))[0].status.state;
    const resources = async () => JSON.parse(await command(["ls", "--all", "--format", "json"], { timeout: 5_000 }))
        .filter(({ id }) => id === project).map(({ id }) => id);
    const remove = async () => {
        await poll(`Apple container ${project} to be removed`, async () => {
            if (!(await resources()).length) return true;
            await command(["rm", "--force", project], { timeout: 8_000 }).catch((error) =>
                diagnostic("postgres-cleanup-retry", { error: error.message }));
            return !(await resources()).length;
        }, 15_000);
    };

    const startAttached = async () => {
        result = undefined;
        let errorOutput = "";
        attached = detached("container", ["start", "--attach", project], { env, stdio: ["ignore", "ignore", "pipe"] });
        attached.child.stderr.setEncoding("utf8").on("data", (chunk) => { errorOutput = (errorOutput + chunk).slice(-8192); });
        void attached.result.then((exit) => { result = { ...exit, stderr: errorOutput }; },
            (error) => { result = { stderr: error.message }; });
        await poll("Apple PostgreSQL container to start", async () => {
            if (result) throw Object.assign(new Error(`container start failed: ${result.stderr || result.code}`), result);
            return await inspect() === "running";
        }, startupTimeout);
    };

    const exec = (envArgs, args, timeout) => command(["exec", ...envArgs, project, ...args], { timeout });
    return {
        async start(cancel) {
            const config = appleService(database);
            for (let attempt = 0; ; attempt++) {
                cancel?.throwIfAborted();
                port = await freePort();
                const args = appleCreateArgs(project, config, port, env);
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
            await poll(`${service} health check and TCP listener`, async () => {
                try {
                    await exec([], config.command, 2_000);
                    return await tcpReady(port, database.prefix === "POSTGRES");
                } catch {
                    return false;
                }
            }, 45_000, cancel);
        },
        address: () => `${loopback}:${port}`,
        sqlClient: () => ["container", "exec", "--interactive", project],
        exec,
        stop: () => command(["stop", "--time", "5", project]),
        kill: () => command(["kill", "--signal", "KILL", project]),
        restart: startAttached,
        async exitCode() {
            const exit = await poll("the attached Apple start client to exit", () => result, 8_000);
            assert.equal(await inspect(), "stopped");
            assert.equal(typeof exit.code, "number", exit.stderr);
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
