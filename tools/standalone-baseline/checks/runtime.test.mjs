import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { appleCreateArgs, selectRuntime } from "../container-runtime.mjs";
import { appleService, databases, manifest, override, parseAppleService, readSettings } from "../database-service.mjs";

test("macOS requires a working Apple runtime unless Docker is explicitly selected", () => {
    const ready = () => {};
    const unused = () => assert.fail("unexpected Apple status check");
    assert.equal(selectRuntime({ env: {}, platform: "darwin", checkApple: ready }), "apple");
    assert.equal(selectRuntime({ env: {}, platform: "linux", checkApple: unused }), "docker");
    assert.equal(selectRuntime({ env: { VW_CONTAINER_RUNTIME: "docker" }, platform: "darwin", checkApple: unused }), "docker");
    assert.equal(selectRuntime({ env: { VW_CONTAINER_RUNTIME: "apple" }, platform: "darwin", checkApple: ready }), "apple");
    assert.throws(() => selectRuntime({ env: { PATH: "/nonexistent" }, platform: "darwin" }), /CLI is missing.*VW_CONTAINER_RUNTIME=docker/);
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
    const environment = Object.fromEntries(postgres.environment);
    assert.equal(environment.DOMAIN, `https://127.0.0.1:${process.env.ROCKET_PORT ?? environment.ROCKET_PORT}`);
    assert.ok(postgres.environment.some(([name, value]) => name === "POSTGRES_DB" && value === readSettings().POSTGRES_DB));
});

test("Apple picks up image bumps and rejects unsupported Compose changes", () => {
    const base = readFileSync(manifest, "utf8");
    const overlay = readFileSync(override, "utf8");
    const parse = (source, extra = overlay) => parseAppleService(source, extra, readSettings(), databases.postgresql);
    const bumped = parse(base.replace(/image: postgres:[^\n]+/, "image: postgres:20"));
    assert.equal(appleCreateArgs("project", bumped, 45678).at(-1), "postgres:20");
    const service = parseAppleService(base, overlay, { ...readSettings(), PGDATA: "/var/lib/postgresql/test" }, databases.postgresql);
    assert.equal(Object.fromEntries(service.environment).PGDATA, "/var/lib/postgresql/test");
    assert.throws(() => parse(base.replace(/image: postgres:[^\n]+/, "$&\n    volumes: []")), /unsupported or repeated property volumes/);
    assert.throws(() => parse(base, overlay.replace("127.0.0.1::5432", "0.0.0.0::5432")), /Cannot read Postgres/);
    assert.throws(() => parse(base.replace('"CMD-SHELL"', '"NONE"')), /expected CMD or CMD-SHELL/);
});
