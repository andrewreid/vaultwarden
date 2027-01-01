// The three database services use a small subset of the Compose manifests. Docker still parses Compose itself.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseEnv } from "node:util";

export const root = resolve(import.meta.dirname, "../..");
export const playwright = join(root, "playwright");
export const fixtureEnv = join(playwright, "test.env");
export const manifest = join(playwright, "docker-compose.yml");
export const override = join(import.meta.dirname, "compose.yml");

export const databases = {
    mariadb: { service: "Mariadb", prefix: "MARIADB", scheme: "mysql", port: 3306 },
    mysql: { service: "Mysql", prefix: "MYSQL", scheme: "mysql", port: 3306 },
    postgresql: { service: "Postgres", prefix: "POSTGRES", scheme: "postgresql", port: 5432 },
};

export function readSettings() {
    return parseEnv(readFileSync(fixtureEnv, "utf8"));
}

// Subset: a top-level services map with two-space service headers, scalar image and env_file, and a healthcheck
// with a JSON-form test array and optional duration/retry fields. Compose's profile and fixed name are ignored.
// The override must reset the name and publish exactly one TCP port on ephemeral IPv4 loopback.
function serviceBlock(source, service) {
    const lines = source.split(/\r?\n/).filter((line) => line.trim() && !line.trimStart().startsWith("#"));
    const start = lines.indexOf(`  ${service}:`);
    assert.ok(lines[0] === "services:" && start > 0 && start === lines.lastIndexOf(`  ${service}:`), "expected one service block");
    const end = lines.findIndex((line, index) => index > start && !line.startsWith("    "));
    return lines.slice(start + 1, end < 0 ? undefined : end);
}

export function parseAppleService(base, overlay, settings, { service, prefix, port }) {
    try {
        const fields = new Map();
        const checks = new Map();
        let key;
        for (const line of serviceBlock(base, service)) {
            const field = line.match(/^ {4}([a-z_]+): *(.*)$/);
            if (field) {
                [, key] = field;
                assert.ok(["image", "env_file", "healthcheck", "ports", "profiles", "container_name"].includes(key) &&
                    !fields.has(key), `unsupported or repeated property ${key}`);
                fields.set(key, field[2]);
            } else if (key === "healthcheck") {
                const check = line.match(/^ {6}(test|start_period|start_interval|interval|timeout|retries): +(.+)$/);
                assert.ok(check && !checks.has(check[1]), `unsupported healthcheck line ${line}`);
                checks.set(check[1], check[2]);
            } else {
                assert.ok(key === "ports" && /^ {6}- \S+$/.test(line), `unsupported line ${line}`);
            }
        }
        assert.match(fields.get("image"), /^[\w./:-]+(?:@sha256:[0-9a-f]{64})?$/);
        assert.equal(fields.get("env_file"), "test.env");
        assert.equal(fields.get("healthcheck"), "");
        assert.deepEqual(serviceBlock(overlay, service).sort(),
            ["    container_name: !reset null", `    ports: !override ["127.0.0.1::${port}"]`]);
        const [mode, ...words] = JSON.parse(checks.get("test"));
        assert.ok(words.length && words.every((word) => typeof word === "string" && word.length));
        assert.ok(mode === "CMD" || (mode === "CMD-SHELL" && words.length === 1), "expected CMD or CMD-SHELL");
        const command = mode === "CMD" ? words : ["/bin/sh", "-c", words[0].replaceAll("$$", "$")];
        // Compose loads every assignment from test.env. Its current expansion syntax uses only
        // ${NAME} and ${NAME:-default}; reject other forms on Apple so newer fixtures cannot drift.
        const expanded = new Map();
        const resolving = new Set();
        function expand(name) {
            if (expanded.has(name)) return expanded.get(name);
            assert.ok(!resolving.has(name), `cyclic environment reference at ${name}`);
            assert.match(name, /^[A-Z0-9_]+$/);
            resolving.add(name);
            const value = settings[name].replace(/\$\{([A-Z0-9_]+)(?::-(.*?))?\}/g, (_, key, fallback) => {
                const previous = process.env[key] ?? (key !== name && Object.hasOwn(settings, key) ? expand(key) : undefined);
                assert.ok(previous !== undefined || fallback !== undefined, `unknown variable ${key} in ${name}`);
                return fallback === undefined ? previous : previous || fallback;
            });
            assert.ok(!/[\r\n$]/.test(value), `unsupported value for ${name}`);
            resolving.delete(name);
            expanded.set(name, value);
            return value;
        }
        const environment = Object.keys(settings).map((name) => [name, expand(name)]);
        assert.ok(expanded.has(`${prefix}_USER`), "missing database environment");
        return { image: fields.get("image"), environment, command, port };
    } catch (error) {
        throw new Error(`Cannot read ${service} from the Compose fixtures for Apple container: ${error.message}`, { cause: error });
    }
}

export function appleService(database) {
    return parseAppleService(readFileSync(manifest, "utf8"), readFileSync(override, "utf8"), readSettings(), database);
}
