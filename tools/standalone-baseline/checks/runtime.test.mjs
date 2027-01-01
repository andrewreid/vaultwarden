import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { appleCreateArgs, selectRuntime } from "../container-runtime.mjs";
import { appleService, databases, manifest, override, parseAppleService, readSettings } from "../database-service.mjs";

test("runtime selection honors an override and probes Apple only by default on macOS", () => {
    const running = () => true;
    const unused = () => assert.fail("unexpected Apple status check");
    assert.equal(selectRuntime({ env: {}, platform: "darwin", status: running }), "apple");
    assert.equal(selectRuntime({ env: {}, platform: "darwin", status: () => false }), "docker");
    assert.equal(selectRuntime({ env: {}, platform: "linux", status: unused }), "docker");
    for (const runtime of ["docker", "apple"]) {
        assert.equal(selectRuntime({ env: { VW_CONTAINER_RUNTIME: runtime }, platform: "darwin", status: unused }), runtime);
    }
    assert.throws(() => selectRuntime({ env: { VW_CONTAINER_RUNTIME: "unknown" } }), /must be docker or apple/);
});

test("Apple reads the database image, health check, environment and port from the Compose fixtures", () => {
    const postgres = appleService(databases.postgresql);
    assert.ok(postgres.image.startsWith("postgres:"));
    assert.deepEqual(postgres.command, ["/bin/sh", "-c", "pg_isready -d ${POSTGRES_DB} -U ${POSTGRES_USER}"]);
    const mysql = appleService(databases.mysql);
    assert.deepEqual(mysql.command, ["mysqladmin", "ping", "-h", "localhost"]);
    assert.deepEqual(appleService(databases.mariadb).command, ["healthcheck.sh", "--connect", "--innodb_initialized"]);
    assert.deepEqual(appleCreateArgs("project", postgres, 45678, { VW_CONTAINER_CPUS: "1", VW_CONTAINER_MEMORY: "768M" }),
        ["--name", "project", "--cpus", "1", "--memory", "768M", "--publish", "127.0.0.1:45678:5432",
            ...postgres.environment.flatMap(([name, value]) => ["--env", `${name}=${value}`]), postgres.image]);
    assert.ok(postgres.environment.every(([name]) => name.startsWith("POSTGRES_")));
    assert.ok(postgres.environment.some(([name, value]) => name === "POSTGRES_DB" && value === readSettings().POSTGRES_DB));
});

test("Apple picks up image bumps and rejects unsupported Compose changes", () => {
    const base = readFileSync(manifest, "utf8");
    const overlay = readFileSync(override, "utf8");
    const parse = (source, extra = overlay) => parseAppleService(source, extra, readSettings(), databases.postgresql);
    assert.equal(parse(base.replace(/image: postgres:[^\n]+/, "image: postgres:20")).image, "postgres:20");
    assert.throws(() => parse(base.replace(/image: postgres:[^\n]+/, "$&\n    volumes: []")), /unsupported or repeated property volumes/);
    assert.throws(() => parse(base, overlay.replace("127.0.0.1::5432", "0.0.0.0::5432")), /Cannot read Postgres/);
    assert.throws(() => parse(base.replace('"CMD-SHELL"', '"NONE"')), /expected CMD or CMD-SHELL/);
});
