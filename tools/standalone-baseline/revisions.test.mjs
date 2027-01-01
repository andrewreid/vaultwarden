import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

import { EXTERNAL_URL, Recorder, Server, encrypted, signUp } from "./lib.mjs";
import { collectionsOf, createOrganization, join, login, many, sendData } from "./through-proxy.mjs";

const local = { skip: EXTERNAL_URL && "needs a server of its own" };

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
    const probe = async (name, count, action) => {
        const errors = [];
        await Promise.all(many(width, async (worker) => {
            for (let round = 0; round < count; round++) {
                const response = await action(worker, round);
                if (response.status !== 200) errors.push([response.status, response.body?.message]);
            }
        }));
        t.diagnostic(`${name}: ${errors.length}/${width * count} errors`);
        if (errors.length) failures[name] = errors[0];
    };

    await probe("cipher create", 6, (i, j) => owner.call("POST", "/api/ciphers", login(`new ${i} ${j}`)));
    await probe("folder create", 6, (i, j) => owner.call("POST", "/api/folders", { name: encrypted(`folder ${i} ${j}`) }));
    await probe("Send create", 6, () => owner.call("POST", "/api/sends", sendData(recorder)));
    await probe("favorite edit", 36, (i, j) => edit(own[i].id, `favorite ${j}`, { favorite: j % 2 === 0 }));
    await probe("shared and own edit", 12, (i, j) => j % 2 === 0
        ? edit(shared[i].id, `shared edit ${j}`, { organizationId: org })
        : edit(own[i].id, `own edit ${j}`));
    await probe("collection access save", 5, (i, j) =>
        owner.call("PUT", `/api/organizations/${org}/collections/${collection}`, {
            name: encrypted(`collection ${i} ${j}`), externalId: null, groups: [],
            users: [{ id: membership, readOnly: j % 2 === 0, hidePasswords: false, manage: false }],
        }));
    assert.deepEqual(failures, {});
});

test("DB-04 InnoDB advances the wire revision past a future stored value", {
    skip: !process.env.VW_BASELINE_MYSQL_CONTAINER && "needs the isolated MySQL or MariaDB harness database",
}, async (t) => {
    const server = await Server.start({ JOB_POLL_INTERVAL_MS: "0" });
    t.after(() => server.stop());
    const owner = await signUp(new Recorder(server), "mysql-clock");
    const { id } = await owner.ok("POST", "/api/ciphers", login("original"));
    const db = new URL(process.env.VW_BASELINE_DATABASE_URL);
    // Only this fixture's user in the disposable compose database.
    assert.match(owner.account.email, /^[a-z0-9@.-]+$/i);
    const query = spawnSync("docker", [
        "exec", "-i", "-e", `MYSQL_PWD=${decodeURIComponent(db.password)}`,
        process.env.VW_BASELINE_MYSQL_CONTAINER, process.env.VW_BASELINE_MYSQL_CLIENT,
        "-u", decodeURIComponent(db.username), db.pathname.slice(1),
    ], {
        input: `UPDATE users SET updated_at='2090-01-01 23:59:59.999999' WHERE email='${owner.account.email}';`,
        encoding: "utf8",
    });
    assert.equal(query.status, 0, query.stderr);
    const revision = () => owner.ok("GET", "/api/accounts/revision-date");
    let last = await revision();
    for (let n = 0; n < 60; n++) {
        await owner.ok("PUT", `/api/ciphers/${id}`, login(`rapid edit ${n}`));
        const next = await revision();
        assert.equal(next, last + 1);
        last = next;
    }
});
