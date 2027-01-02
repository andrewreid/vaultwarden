// Opt-in paired measurements. Point VW_BASELINE_BIN at each immutable build in turn.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { connect, createServer } from "node:net";
import { cpus } from "node:os";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { sql } from "./database.mjs";
import { messageReader } from "./pg-proxy.mjs";
import { CLIENT_VERSION, PASSWORD_HASH, Recorder, Server, encrypted, signUp } from "./lib.mjs";
import { collectionsOf, createOrganization, importData, join, login, needsPostgres } from "./through-proxy.mjs";

const options = { skip: needsPostgres.skip || (process.env.VW_DB08_LOAD !== "1" && "opt-in DB-08 load measurement"), timeout: 300_000 };

async function delayDatabase(t) {
    const upstream = new URL(process.env.VW_BASELINE_DATABASE_URL);
    const upstreamHost = upstream.hostname;
    const upstreamPort = Number(upstream.port || 5432);
    const sockets = new Set();
    let lag = 0;
    const errors = { "40P01": 0, "55P03": 0 };
    const proxy = createServer((client) => {
        const server = connect(upstreamPort, upstreamHost);
        const close = () => { client.destroy(); server.destroy(); };
        for (const socket of [client, server]) {
            socket.setNoDelay(true);
            sockets.add(socket);
            socket.on("error", close);
            socket.on("close", () => { sockets.delete(socket); close(); });
        }
        client.on("data", (bytes) => server.write(bytes));
        server.on("data", messageReader((type, bytes) => {
            if (type !== "E") return;
            const code = bytes.subarray(5).toString("utf8").split("\0").find((field) => field.startsWith("C"))?.slice(1);
            if (Object.hasOwn(errors, code)) errors[code]++;
        }));
        server.on("data", (bytes) => {
            if (lag) setTimeout(() => { if (!client.destroyed) client.write(bytes); }, lag);
            else client.write(bytes);
        });
    });
    await new Promise((resolve) => proxy.listen(0, "127.0.0.1", resolve));
    t.after(() => {
        for (const socket of sockets) socket.destroy();
        return new Promise((resolve) => proxy.close(resolve));
    });
    upstream.hostname = "127.0.0.1";
    upstream.port = proxy.address().port;
    upstream.searchParams.set("sslmode", "disable");
    return { url: upstream.href, errors: () => ({ ...errors }), setLag: (ms) => { lag = ms; } };
}

const percentile = (sorted, p) => sorted.length ? Math.round(sorted[Math.ceil(sorted.length * p) - 1]) : null;
function summarize(samples) {
    const statuses = {};
    for (const { status } of samples) statuses[status] = (statuses[status] ?? 0) + 1;
    const ok = samples.filter(({ status }) => status === 200).map(({ ms }) => ms).sort((a, b) => a - b);
    return { statuses, p50: percentile(ok, 0.50), p95: percentile(ok, 0.95), max: percentile(ok, 1) };
}

async function timed(action) {
    const start = performance.now();
    let status;
    try { ({ status } = await action()); }
    catch (error) { status = error.name; }
    const end = performance.now();
    return { status, ms: end - start, start, end };
}

const cpu = () => cpus().reduce(([idle, total], { times }) =>
    [idle + times.idle, total + Object.values(times).reduce((sum, value) => sum + value, 0)], [0, 0]);

for (const size of [1000, 2000]) test(`DB-08 load ${size} grants`, options, async (t) => {
    const pool = Number(process.env.VW_DB08_POOL ?? 24);
    const writerCount = pool === 10 ? 14 : 6;
    const db = await delayDatabase(t);
    const server = await Server.start({ DATABASE_URL: db.url, DATABASE_MAX_CONNS: String(pool), JOB_POLL_INTERVAL_MS: "0",
        ORG_GROUPS_ENABLED: "true", EVENTS_ENABLED: "false" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "load-owner");
    const outsider = await signUp(recorder, "load-outside-organization");
    await createOrganization(outsider);
    const { id: org } = await createOrganization(owner);
    const [touched] = await collectionsOf(owner, org);
    const { id: untouched } = await owner.ok("POST", `/api/organizations/${org}/collections`, {
        name: encrypted("independent"), users: [], groups: [],
    });
    const affectedCount = writerCount / 2;
    const writers = await Promise.all(Array.from({ length: writerCount }, (_, n) => signUp(recorder, `load-writer-${n}`)));
    const affected = writers.slice(0, affectedCount);
    const unaffected = writers.slice(affectedCount);
    const memberIds = await join(owner, org, [touched], affected);
    const independentIds = await join(owner, org, [untouched], unaffected);
    const importer = await signUp(recorder, "load-independent-importer");
    const [importerMember] = await join(owner, org, [untouched], [importer]);
    await owner.ok("PUT", `/api/organizations/${org}/collections/${untouched}`, {
        name: encrypted("independent"), users: [...independentIds, importerMember].map((id) => ({ id, manage: true })), groups: [],
    });
    const [template] = memberIds;
    const prefix = `load-${org.slice(0, 8)}-`;
    await sql(server, `INSERT INTO users SELECT (jsonb_populate_record(NULL::users, to_jsonb(u) || jsonb_build_object(
        'uuid', '${prefix}' || i, 'email', '${prefix}' || i || '@example.invalid'))).* FROM users u
        JOIN users_organizations m ON m.user_uuid=u.uuid CROSS JOIN generate_series(1, ${size - affectedCount}) i
        WHERE m.uuid='${template}';
        INSERT INTO users_organizations SELECT (jsonb_populate_record(NULL::users_organizations, to_jsonb(m) ||
        jsonb_build_object('uuid', gen_random_uuid()::text, 'user_uuid', '${prefix}' || i))).*
        FROM users_organizations m CROSS JOIN generate_series(1, ${size - affectedCount}) i WHERE m.uuid='${template}'`);
    const synthetic = await sql(server, `SELECT uuid FROM users_organizations WHERE org_uuid='${org}'
        AND user_uuid LIKE '${prefix}%' ORDER BY uuid`);
    const members = [...memberIds, ...synthetic];
    assert.equal(members.length, size);
    const users = members.map((id) => ({ id }));
    const groupData = { name: "load group", users: memberIds, collections: [{ id: touched }] };
    const { id: group } = await owner.ok("POST", `/api/organizations/${org}/groups`, groupData);
    const create = (writer, destination, name) => writer.call("POST", "/api/ciphers/create", {
        cipher: login(name, { organizationId: org }), collectionIds: [destination],
    });
    const ciphers = await Promise.all(writers.map(async (writer, i) => {
        const result = await create(writer, i < affectedCount ? touched : untouched, "existing load item");
        assert.equal(result.status, 200);
        return result.body.id;
    }));
    const edit = (i) => writers[i].call("PUT", `/api/ciphers/${ciphers[i]}`, login("editing", { organizationId: org }));

    async function measure(name, action, { purge = false, importing = false } = {}) {
        const [deadlocksBefore] = await sql(server, "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()");
        const errorsBefore = db.errors();
        const [idleBefore, cpuBefore] = cpu();
        const samples = { affected: [], unaffected: [], outsider: [] };
        let running = true;
        const loop = async (cohort, pace, operation) => {
            while (running) {
                samples[cohort].push(await timed(operation));
                await delay(pace);
            }
        };
        const work = writers.map(async (writer, i) => {
            await delay(i * 20);
            const isAffected = i < affectedCount;
            return loop(isAffected ? "affected" : "unaffected", 200,
                () => purge && !isAffected ? create(writer, untouched, "created during purge") : edit(i));
        });
        work.push(loop("outsider", 50, () => outsider.call("GET", "/api/folders")));
        await delay(800);
        let imported;
        if (importing) {
            imported = timed(() => importer.call("POST", `/api/ciphers/import-organization?organizationId=${org}`, {
                ...importData(250), collections: [{ id: untouched, name: encrypted("independent") }],
                collectionRelationships: Array.from({ length: 250 }, (_, key) => ({ key, value: 0 })),
            }));
            await delay(250);
        }
        const admin = await timed(action);
        running = false;
        await Promise.all(work);
        const [deadlocksAfter] = await sql(server, "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()");
        const [idleAfter, cpuAfter] = cpu();
        const errorsAfter = db.errors();
        const sqlStates = Object.fromEntries(Object.keys(errorsBefore).map((code) => [code, errorsAfter[code] - errorsBefore[code]]));
        const result = {
            name, size, pool, role: process.env.VW_DB08_LOAD_ROLE, run: process.env.VW_DB08_LOAD_RUN, admin: { ...admin, ms: Math.round(admin.ms) },
            ...Object.fromEntries(Object.entries(samples).map(([key, value]) =>
                [key, summarize(value.filter(({ start, end }) => start <= admin.end && end >= admin.start))])),
            ...(purge && { createsCompletedDuringPurge: samples.unaffected.filter(({ start, end, status }) =>
                start >= admin.start && end <= admin.end && status === 200).length }),
            deadlocks: Number(deadlocksAfter) - Number(deadlocksBefore),
            sqlStates,
            lockTimeouts: sqlStates["55P03"],
            hostBusy: Math.round(100 * (1 - (idleAfter - idleBefore) / (cpuAfter - cpuBefore))),
            ...(imported && { import: await imported }),
        };
        t.diagnostic(`DB08_LOAD ${JSON.stringify(result)}`);
    }

    // The administrator uses a longer client deadline than the paced writers.
    const change = (method, path, body) => fetch(server.url + path, {
        method, headers: { "Content-Type": "application/json", "Bitwarden-Client-Name": "web",
            "Bitwarden-Client-Version": CLIENT_VERSION, "Device-Type": "9", Authorization: `Bearer ${owner.token}` },
        body: JSON.stringify(body), signal: AbortSignal.timeout(90_000),
    }).then(async (response) => { await response.arrayBuffer(); return response; });
    const editGroup = () => change("PUT", `/api/organizations/${org}/groups/${group}`, { ...groupData, users: members });
    db.setLag(1);
    await measure("group", editGroup);
    await measure("collection", () => change("PUT", `/api/organizations/${org}/collections/${touched}`, {
        name: encrypted("replacement"), groups: [], users,
    }));
    await measure("bulk access", () => change("POST", `/api/organizations/${org}/collections/bulk-access`, {
        collectionIds: [touched], groups: [], users,
    }));
    if (size === 2000) {
        await measure("group during unrelated import", editGroup, { importing: true });
        db.setLag(0);
        const myItems = randomUUID();
        await sql(server, `INSERT INTO collections (uuid, org_uuid, name, default_user_uuid)
            SELECT '${myItems}', '${org}', c.name, m.user_uuid FROM collections c, users_organizations m
            WHERE c.uuid='${touched}' AND m.uuid='${template}';
            INSERT INTO users_collections (user_uuid, collection_uuid, read_only, hide_passwords, manage)
            SELECT user_uuid, '${myItems}', false, false, true FROM users_organizations WHERE uuid='${template}'`);
        assert.equal((await create(affected[0], myItems, "protected during purge")).status, 200);
        const [existing] = await sql(server, `SELECT count(*) FROM ciphers WHERE organization_uuid='${org}'`);
        await sql(server, `WITH inserted AS (
            INSERT INTO ciphers SELECT (jsonb_populate_record(NULL::ciphers, to_jsonb(c) ||
                jsonb_build_object('uuid', gen_random_uuid()::text))).*
            FROM ciphers c CROSS JOIN generate_series(1, ${3000 - Number(existing)}) WHERE c.uuid='${ciphers[0]}'
            RETURNING uuid
        ) INSERT INTO ciphers_collections (cipher_uuid, collection_uuid) SELECT uuid, '${touched}' FROM inserted`);
        await measure("purge", () => change("POST", `/api/ciphers/purge?organizationId=${org}`, { masterPasswordHash: PASSWORD_HASH }),
            { purge: true });
    }
});
