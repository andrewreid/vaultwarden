import assert from "node:assert/strict";
import { test } from "node:test";

import { totpCodes } from "./authenticators.mjs";
import { sql, withInnoDbRowLock } from "./database.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, encrypted, signUp, until } from "./lib.mjs";
import { collectionsOf, createOrganization, join, login, many, sendData, sync } from "./through-proxy.mjs";

const local = { skip: EXTERNAL_URL && "needs a server of its own" };
const isolatedInnoDb = !EXTERNAL_URL && process.env.VW_BASELINE_SQL_CLIENT &&
    process.env.VW_BASELINE_DATABASE_URL?.startsWith("mysql:");
const innodb = { skip: !isolatedInnoDb && "needs the isolated MySQL or MariaDB harness database" };
const grant = (id) => ({ id, readOnly: false, hidePasswords: false, manage: false });

async function probe(t, failures, name, width, count, action) {
    const started = performance.now();
    const errors = [];
    await Promise.all(many(width, async (worker) => {
        for (let round = 0; round < count; round++) {
            const response = await action(worker, round);
            if (response.status !== 200) errors.push([response.status, response.body?.message]);
        }
    }));
    const total = width * count;
    t.diagnostic(`${name}: ${errors.length}/${total} errors, ${Math.round(1000 * total / (performance.now() - started))} req/s`);
    if (errors.length) failures[name] = errors[0];
}

const createShared = (device, organizationId, collection, name) => device.call("POST", "/api/ciphers/create", {
    cipher: login(name, { organizationId }), collectionIds: [collection],
});

async function organizationWithMembers(recorder, size) {
    const owner = await signUp(recorder, "parallel-owner");
    const devices = [owner];
    for (let i = 1; i < size; i++) devices.push(await signUp(recorder, `parallel-member-${i}`));
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const members = await join(owner, org, [collection], devices.slice(1));
    return { owner, devices, org, collection, members };
}

test("DB-04 parallel writes keep succeeding on one revision stream", local, async (t) => {
    const server = await Server.start({ DATABASE_MAX_CONNS: "16", JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "parallel-owner");
    const recipient = await signUp(recorder, "parallel-recipient");
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [membership] = await join(owner, org, [collection], [recipient]);
    const width = 8;
    const own = [];
    const shared = [];
    for (let i = 0; i < width; i++) {
        own.push(await owner.ok("POST", "/api/ciphers", login(`seed ${i}`)));
        shared.push(await owner.ok("POST", "/api/ciphers/create", {
            cipher: login(`shared ${i}`, { organizationId: org }), collectionIds: [collection],
        }));
    }
    const edit = (id, name, extra) => owner.call("PUT", `/api/ciphers/${id}`, login(name, extra));

    const failures = {};
    const run = (name, count, action) => probe(t, failures, name, width, count, action);

    await run("cipher create", 6, (i, j) => owner.call("POST", "/api/ciphers", login(`new ${i} ${j}`)));
    await run("folder create", 6, (i, j) => owner.call("POST", "/api/folders", { name: encrypted(`folder ${i} ${j}`) }));
    await run("Send create", 6, () => owner.call("POST", "/api/sends", sendData(recorder)));
    await run("favorite edit", 36, (i, j) => edit(own[i].id, `favorite ${j}`, { favorite: j % 2 === 0 }));
    await run("shared and own edit", 12, (i, j) => j % 2 === 0
        ? edit(shared[i].id, `shared edit ${j}`, { organizationId: org })
        : edit(own[i].id, `own edit ${j}`));
    await run("collection access save", 5, (i, j) =>
        owner.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted(`collection ${i} ${j}`), externalId: null, groups: [],
            users: [{ id: membership, readOnly: j % 2 === 0, hidePasswords: false, manage: false }],
        }));
    assert.deepEqual(failures, {});
});

test("DB-04 organization writes succeed across concurrent actors", local, async (t) => {
    const server = await Server.start({ DATABASE_MAX_CONNS: "16", JOB_POLL_INTERVAL_MS: "0", ORG_GROUPS_ENABLED: "true" });
    t.after(() => server.stop());
    const { owner, devices, org, collection, members } = await organizationWithMembers(new Recorder(server), 5);
    const failures = {};
    const run = (name, width, count, action) => probe(t, failures, name, width, count, action);
    const create = (i, j) => createShared(devices[i], org, collection, `new shared ${i} ${j}`);
    const items = [];
    for (let i = 0; i < devices.length; i++) {
        const { status, body } = await create(i, "seed");
        assert.equal(status, 200, JSON.stringify(body));
        items.push(body.id);
    }
    await run("organization cipher creates", devices.length, 10, create);
    await run("organization cipher creates and shared edits", devices.length, 10, (i, j) => j % 2 === 0
        ? create(i, j)
        : devices[i].call("PUT", `/api/ciphers/${items[i]}`, login(`edit shared ${i} ${j}`, { organizationId: org })));
    await run("organization cipher creates with two actors", 2, 30, (i, j) => create(i + 1, j));

    // Use two different administrators and reverse their member lists. Neither grants access to itself.
    await owner.ok("PUT", `/api/organizations/${org}/users/${members[0]}`, { type: 1, collections: [grant(collection)] });
    const targets = members.slice(1);
    const grants = (i) => i === 0 ? targets : targets.toReversed();
    const groupData = (i) => ({ name: "Group", externalId: null, users: grants(i), collections: [grant(collection)] });
    const group = await owner.ok("POST", `/api/organizations/${org}/groups`, groupData(0));
    await run("group edits with opposing member order", 2, 12, (i) =>
        devices[i].call("PUT", `/api/organizations/${org}/groups/${group.id}`, groupData(i)));
    await run("collection grants with opposing member order", 2, 12, (i, j) =>
        devices[i].call("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted(`collection ${i} ${j}`), externalId: null, groups: [grant(group.id)], users: grants(i).map(grant),
        }));
    assert.deepEqual(failures, {});
});

test("DB-04 InnoDB locks the smallest affected user before any larger user", innodb, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const { devices, org, collection } = await organizationWithMembers(new Recorder(server), 3);
    const users = await Promise.all(devices.map(async (device) => ({ device, uuid: (await sync(device)).profile.id })));
    users.sort((a, b) => a.uuid.localeCompare(b.uuid));
    for (const { uuid } of users) assert.match(uuid, /^[0-9a-f-]{36}$/);
    const lock = (uuid) => `SELECT uuid FROM users WHERE uuid = '${uuid}' FOR UPDATE`;
    let request;
    try {
        await withInnoDbRowLock(lock(users[0].uuid), async () => {
            request = createShared(users.at(-1).device, org, collection, "wait for smallest user");
            const early = request.then(({ status }) => { throw new Error(`Organization cipher create completed early (${status})`); });
            const waiting = waitForUserLock(server);
            await Promise.race([early, waiting]);
            // Each NOWAIT query has its own transaction. Any larger UUID held by the request fails.
            for (const { uuid } of users.slice(1)) {
                assert.deepEqual(await sql(server, `START TRANSACTION; ${lock(uuid)} NOWAIT; ROLLBACK`), [uuid]);
            }
        });
    } finally {
        if (request) assert.equal((await request).status, 200);
    }
});

function waitForUserLock(server) {
    return until("the organization write is waiting on its user locks", async () => {
        const [count] = await sql(server, "SELECT COUNT(*) FROM information_schema.PROCESSLIST " +
            "WHERE ID <> CONNECTION_ID() AND REPLACE(INFO, CHAR(96), '') LIKE '%FROM users%FOR UPDATE%'");
        return Number(count) > 0;
    }, 5_000);
}

const renameCollection = (owner, org, collection, name) =>
    owner.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
        name: encrypted(name), externalId: null, groups: [], users: [],
    });

test("DB-04 InnoDB relocks when an invite changes a waiting writer's scope", innodb, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const { owner, org, collection } = await organizationWithMembers(recorder, 1);
    const newcomer = await signUp(recorder, "invite-race");
    const ownerId = (await sync(owner)).profile.id;
    const newcomerId = (await sync(newcomer)).profile.id;
    for (const id of [org, collection, ownerId, newcomerId]) assert.match(id, /^[0-9a-f-]{36}$/);
    const revision = () => newcomer.ok("GET", "/api/accounts/revision-date");
    const before = await revision();
    let request;
    // Stage the same confirmed membership rows an invite and confirmation would leave. Publish them
    // as the blocking transaction releases the owner's lock, after the edit has discovered its scope.
    await withInnoDbRowLock(`SELECT uuid FROM users WHERE uuid = '${ownerId}' FOR UPDATE;
        INSERT INTO users_organizations (uuid, user_uuid, org_uuid, access_all, akey, status, atype)
        VALUES (UUID(), '${newcomerId}', '${org}', true, '', 2, 2)`, async () => {
        request = renameCollection(owner, org, collection, "renamed after invite");
        const early = request.then(({ status }) => { throw new Error(`Collection edit completed early (${status})`); });
        await Promise.race([early, waitForUserLock(server)]);
    }, { commit: true });
    const response = await request;
    t.diagnostic(`collection edit with a pending invite: HTTP ${response.status}`);
    assert.equal(response.status, 200, JSON.stringify(response.body));
    assert.ok((await revision()) > before);
});

test("DB-04 InnoDB rolls back when a write queues an unplanned revision", {
    ...innodb,
    skip: innodb.skip || (process.env.VW_BASELINE_INNODB_STATEMENT === "1" &&
        "STATEMENT mode retains the server snapshot, so late grants can be absent from the revision read"),
}, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const { owner, org, collection } = await organizationWithMembers(recorder, 1);
    const outsider = await signUp(recorder, "unplanned-recipient");
    const outsiderId = (await sync(outsider)).profile.id;
    for (const id of [org, collection, outsiderId]) assert.match(id, /^[0-9a-f-]{36}$/);
    const getName = async () => (await owner.ok("GET", `/api/organizations/${org}/collections`))
        .data.find(({ id }) => id === collection).name;
    const before = await getName();
    let request;
    // The edit can lock the existing users and verify its scope, but must then wait to write the
    // collection. Publish a legacy direct grant at that point, too late for scope revalidation.
    await withInnoDbRowLock(`SELECT uuid FROM collections WHERE uuid = '${collection}' FOR UPDATE;
        INSERT INTO users_collections (user_uuid, collection_uuid, read_only, hide_passwords, manage)
        VALUES ('${outsiderId}', '${collection}', false, false, false)`, async () => {
        request = renameCollection(owner, org, collection, "must roll back");
        const early = request.then(({ status }) => { throw new Error(`Collection edit completed early (${status})`); });
        const writing = until("the collection write is waiting on its row", async () => {
            const [count] = await sql(server, "SELECT COUNT(*) FROM information_schema.PROCESSLIST " +
                "WHERE ID <> CONNECTION_ID() AND REPLACE(INFO, CHAR(96), '') LIKE 'INSERT INTO collections%ON DUPLICATE KEY UPDATE%'");
            return Number(count) > 0;
        }, 5_000);
        await Promise.race([early, writing]);
    }, { commit: true });
    const response = await request;
    assert.equal(response.status, 400, JSON.stringify(response.body));
    assert.match(response.body.message, /users affected by this change were not all locked/);
    assert.equal(await getName(), before);
    assert.deepEqual(await sql(server, `SELECT user_uuid FROM users_collections WHERE user_uuid = '${outsiderId}'`), [outsiderId]);
});

test("DB-04 InnoDB supports statement-based binary logging", {
    skip: (!isolatedInnoDb || process.env.VW_BASELINE_INNODB_STATEMENT !== "1") && "needs a statement-mode server",
}, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    assert.deepEqual(await sql(server, "SELECT @@GLOBAL.binlog_format"), ["STATEMENT"]);
    assert.deepEqual(await sql(server, "SELECT @@GLOBAL.log_bin"), ["1"]);
    const owner = await signUp(new Recorder(server), "statement-mode");
    const revision = () => owner.ok("GET", "/api/accounts/revision-date");
    let last = await revision();
    for (const write of [
        () => owner.ok("POST", "/api/folders", { name: encrypted("statement-mode folder") }),
        async () => {
            const { id } = await owner.ok("POST", "/api/ciphers", login("statement-mode cipher"));
            await owner.ok("PUT", `/api/ciphers/${id}`, login("statement-mode edit"));
        },
    ]) {
        await write();
        const next = await revision();
        assert.ok(next > last);
        last = next;
    }
    assert.equal(server.log.match(/binlog_format=STATEMENT: using the configured transaction isolation/g)?.length, 1);
});

test("DB-04 InnoDB advances the wire revision past a future stored value", innodb, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const owner = await signUp(new Recorder(server), "mysql-clock");
    const { id } = await owner.ok("POST", "/api/ciphers", login("original"));
    // Only this fixture's user in the disposable compose database.
    assert.match(owner.account.email, /^[a-z0-9@.-]+$/i);
    await sql(server, `UPDATE users SET updated_at='2090-01-01 23:59:59.999999' WHERE email='${owner.account.email}'`);
    const revision = () => owner.ok("GET", "/api/accounts/revision-date");
    let last = await revision();
    for (let n = 0; n < 60; n++) {
        await owner.ok("PUT", `/api/ciphers/${id}`, login(`rapid edit ${n}`));
        const next = await revision();
        assert.equal(next, last + 1);
        last = next;
    }
});


test("DB-04 InnoDB factor removal revises membership under the two-step policy", innodb, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const { owner, devices, org } = await organizationWithMembers(recorder, 2);
    const member = devices[1];
    const secret = { masterPasswordHash: PASSWORD_HASH };
    const { authenticator, userVerificationToken } = await member.ok("POST", "/api/two-factor/get-authenticator", secret);
    const [token] = await totpCodes(authenticator.key);
    await member.ok("PUT", "/api/two-factor/authenticator", { key: authenticator.key, token, userVerificationToken });
    await owner.ok("PUT", `/api/organizations/${org}/policies/0`, { policy: { enabled: true, data: null } });
    const before = await member.ok("GET", "/api/accounts/profile");
    assert.equal(before.organizations.length, 1);
    const revision = await member.ok("GET", "/api/accounts/revision-date");
    const removal = await member.ok("POST", "/api/two-factor/get-authenticator", secret);
    await member.ok("DELETE", "/api/two-factor/authenticator", {
        key: removal.authenticator.key, userVerificationToken: removal.userVerificationToken,
    });
    assert.equal((await member.ok("GET", "/api/accounts/profile")).organizations.length, 0);
    assert.ok((await member.ok("GET", "/api/accounts/revision-date")) > revision);
});

test("DB-04 InnoDB scope growth under 300-address invite bursts", {
    ...innodb,
    skip: innodb.skip || (process.env.VW_BASELINE_REVISION_BURST !== "1" && "set VW_BASELINE_REVISION_BURST=1"),
}, async (t) => {
    const failures = [];
    for (const shape of ["bulk invite with collection edits", "back-to-back invites with organization creates"]) {
        const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0", DATABASE_MAX_CONNS: "16" });
        try {
            const recorder = new Recorder(server);
            const { owner, devices, org, collection } = await organizationWithMembers(recorder, 4);
            for (const member of devices.slice(1)) {
                const { data } = await owner.ok("GET", `/api/organizations/${org}/users`);
                const id = data.find(({ email }) => email === member.account.email).id;
                await owner.ok("PUT", `/api/organizations/${org}/users/${id}`, { type: 1, collections: [grant(collection)] });
            }
            let inviting = true;
            const batches = shape.startsWith("bulk") ? 1 : 6;
            const invitation = (async () => {
                for (let batch = 0; batch < batches; batch++) {
                    await owner.ok("POST", `/api/organizations/${org}/users/invite`, {
                        emails: many(300 / batches, (n) => `burst-${recorder.suffix}-${batch}-${n}@baseline.example`),
                        type: 2, groups: [], collections: [], permissions: {},
                    });
                }
            })().finally(() => { inviting = false; });
            let count = 0;
            const errors = [];
            const writes = devices.slice(1).map(async (actor, worker) => {
                for (let round = 0; round < 500 && (inviting || round < 10); round++) {
                    const response = shape.startsWith("bulk")
                        ? await renameCollection(actor, org, collection, `burst edit ${worker} ${round}`)
                        : await createShared(actor, org, collection, `burst create ${worker} ${round}`);
                    count++;
                    if (response.status !== 200) errors.push([response.status, response.body?.message ?? response.body?.error]);
                }
            });
            await Promise.all([invitation, ...writes]);
            t.diagnostic(`${shape}: ${errors.length}/${count} refused`);
            failures.push(...errors);
        } finally {
            await server.stop();
        }
    }
    assert.ok(failures.every(([status, error]) => status === 503 && error === "temporarily_unavailable"),
        JSON.stringify(failures));
});
