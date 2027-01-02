import { randomBytes } from "node:crypto";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { constants, tmpdir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { createDatabase, detached, selectRuntime } from "./container-runtime.mjs";
import { databases, readSettings, root } from "./database-service.mjs";

const here = import.meta.dirname;
const [backend, ...args] = process.argv.slice(2);
if (backend !== "sqlite" && !Object.hasOwn(databases, backend)) {
    console.error("Usage: tools/standalone-baseline/run.sh <sqlite|mariadb|mysql|postgresql> [<node --test args>]");
    process.exit(2);
}

const deadline = process.env.VW_BASELINE_DEADLINE_SECONDS || "900";
if (!/^[1-9][0-9]{0,4}$/.test(deadline) || Number(deadline) > 86_400) {
    console.error("VW_BASELINE_DEADLINE_SECONDS has to be a number of seconds from 1 to 86400");
    process.exit(2);
}

const interrupted = new AbortController();
let interruptionCode;
let active;
const interrupt = (code) => {
    if (interrupted.signal.aborted) return;
    interruptionCode = code;
    interrupted.abort();
    active?.kill();
};
for (const name of ["SIGHUP", "SIGINT", "SIGTERM"]) {
    process.on(name, () => interrupt(128 + constants.signals[name]));
}

let status = 1;
let scratch;
let db;
let timer;

async function run(executable, args, options) {
    interrupted.signal.throwIfAborted();
    const task = active = detached(executable, args, { ...options, stdio: ["ignore", "inherit", "inherit"] });
    try {
        const { code, signal } = await task.result;
        return code ?? 128 + constants.signals[signal];
    } finally {
        // Test fixtures and builds can spawn children. The detached group is ours even after its leader exits.
        task.kill();
        active = undefined;
    }
}

async function baseline() {
    const external = process.env.VW_BASELINE_URL;
    const database = external ? undefined : databases[backend];
    let runtime;
    if (database) {
        try {
            runtime = selectRuntime();
        } catch (error) {
            console.error(error.message);
            return 2;
        }
        console.error(`Container runtime: ${runtime}`);
    }
    scratch = mkdtempSync(join(tmpdir(), "vw-baseline-run-"));

    const s3 = process.env.VW_BASELINE_FILE_STORAGE === "s3";
    if (!external && !process.env.VW_BASELINE_BIN) {
        const target = process.env.CARGO_TARGET_DIR || join(root, "target");
        const targetDir = isAbsolute(target) ? target : resolve(target);
        const features = "sqlite,mysql,postgresql" + (s3 ? ",s3" : "");
        const code = await run("cargo", ["build", "--locked", "--target-dir", targetDir, "--features", features], { cwd: root });
        if (code) return code;
        process.env.VW_BASELINE_BIN = join(targetDir, "debug/vaultwarden");
    }

    timer = setTimeout(() => {
        if (active && (active.child.exitCode !== null || active.child.signalCode !== null)) return;
        console.error(`The database startup and tests did not finish within ${deadline} seconds (VW_BASELINE_DEADLINE_SECONDS)`);
        interrupt(124);
    }, Number(deadline) * 1_000);

    if (database) {
        const project = `vw-baseline-${process.pid}-${randomBytes(4).toString("hex")}`;
        db = createDatabase(runtime, project, database);
        // Startup is in its own group. On cancellation, let the in-flight create finish before down/rm.
        await db.start(interrupted.signal);
        interrupted.signal.throwIfAborted();
        const address = await db.address();
        const settings = readSettings();
        const user = settings[`${database.prefix}_USER`];
        const password = settings[`${database.prefix}_PASSWORD`];
        const name = settings[`${database.prefix}_${backend === "postgresql" ? "DB" : "DATABASE"}`];
        if (!user || !password || !name) throw new Error(`Missing fixture credentials for ${database.service}`);
        process.env.VW_BASELINE_DATABASE_URL = `${database.scheme}://${encodeURIComponent(user)}:${encodeURIComponent(password)}@${address}/${encodeURIComponent(name)}`;

        const clientPrefix = await db.sqlClient();
        const mysqlArgs = (user, password) => [backend, `--user=${user}`, `--password=${password}`, "--batch", "--skip-column-names", name];
        const sqlArgs = backend === "postgresql"
            ? ["psql", `--username=${user}`, `--dbname=${name}`, "--quiet", "--no-align", "--tuples-only", "--set=ON_ERROR_STOP=1"]
            : mysqlArgs(user, password);
        const client = [...clientPrefix, ...sqlArgs];
        process.env.VW_BASELINE_SQL_CLIENT = client.join(" ");
        process.env.VW_BASELINE_SQL_CLIENT_ARGS = JSON.stringify(client);

        // The bootstrap fixtures create databases. The PostgreSQL fixture user already has this privilege.
        const admin = backend === "postgresql" ? client : [...clientPrefix, ...mysqlArgs("root", settings[`${database.prefix}_ROOT_PASSWORD`])];
        process.env.VW_BASELINE_SQL_ADMIN = admin.join(" ");
        process.env.VW_BASELINE_SQL_ADMIN_ARGS = JSON.stringify(admin);
    }

    const fixtures = s3 ? ["file-operations.test.mjs", "fil-03.test.mjs"] : readdirSync(here).filter((file) => file.endsWith(".test.mjs")).sort();
    // A group member keeps the ID allocated if the runner exits before the supervisor kills its descendants.
    const holdGroup = 'while kill -0 "$1"; do sleep 1; done >/dev/null 2>&1 & shift; exec "$@"';
    return await run("bash", ["-c", holdGroup, "baseline-tests", String(process.pid), process.execPath,
        "--test", "--test-concurrency=1", "--test-timeout=120000", "--test-force-exit",
        ...args, ...fixtures.map((file) => join(here, file))], { env: { ...process.env, TMPDIR: scratch } });
}

try {
    status = await baseline();
} catch (error) {
    if (!interrupted.signal.aborted) {
        console.error(error.stderr?.trim() || error.message);
        status = Number.isInteger(error.code) && error.code > 0 ? error.code : 1;
    }
} finally {
    clearTimeout(timer);
    try {
        await db?.close();
    } catch (error) {
        console.error(`Cleanup failed: ${error.message}`);
    }
    if (scratch) {
        try {
            rmSync(scratch, { recursive: true, force: true, maxRetries: 3 });
        } catch (error) {
            console.error(`Cleanup failed: ${error.message}`);
        }
    }
    process.exitCode = interruptionCode ?? status;
}
