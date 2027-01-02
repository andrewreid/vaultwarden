// What depends on how the process is started: its configuration, its jobs, and what it keeps over a restart.
// These fixtures start their own servers, so they don't run against one that is already running.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";

import { adminDiagnostics, normalizeAdminDiagnostics, standaloneDiagnosticsKeys } from "./admin-diagnostics.mjs";
import { JOBS, WITH_EVENTS, eager, eagerJobs, jobsThatRan, runs } from "./jobs.mjs";
import { EXTERNAL_URL, Recorder, Server, boundedFetch, encrypted, matchesExpected, normalize, signUp, until } from "./lib.mjs";

const options = { skip: EXTERNAL_URL && "needs to start the server itself" };

// How the diagnostics mask an address: see `privacy_mask` in src/config.rs
const masked = (value) => {
    let colon = false;
    return Array.from(value, (char, i) => {
        if (char === ":" && i < 11) {
            colon = true;
            return char;
        }
        return char === "," || (char === "/" && i < 13 && colon) ? char : "*";
    }).join("");
};

const expiredSend = {
    type: 0,
    authType: 2,
    key: encrypted("Send key"),
    name: encrypted("Send"),
    text: { text: encrypted("text"), hidden: false },
    deletionDate: new Date(Date.now() - 60_000).toISOString(),
    disabled: false,
};

test("effective configuration", options, async (t) => {
    const server = await Server.start();
    try {
        const recorder = new Recorder(server);
        const { status, body } = await recorder.call("admin", "GET", "/admin/diagnostics/config", {
            headers: { Accept: "application/json" },
        });
        assert.equal(status, 200);
        const folder = body.data_folder;
        // These depend on the address and the database of the run, and so does the length of their masks
        const perRun = {
            domain: masked(server.url),
            domain_origin: masked(server.url),
            sso_callback_path: masked(`${server.url}/identity/connect/oidc-signin`),
            database_url: masked(process.env.VW_BASELINE_DATABASE_URL ?? `sqlite://${folder}/db.sqlite3`),
        };
        for (const [key, value] of Object.entries(perRun)) {
            assert.equal(body[key], value, key);
            body[key] = "<masked>";
        }
        for (const [key, value] of Object.entries(body)) {
            if (typeof value === "string") body[key] = value.replaceAll(folder, "<data>");
        }
        matchesExpected(t, "configuration", body);
    } finally {
        await server.stop();
    }
});

test("standalone admin pages match their goldens", {
    skip: options.skip || (process.env.VW_BASELINE_DATABASE_URL && "the HTML fixture uses SQLite"),
}, async (t) => {
    const server = await Server.start({
        DATA_FOLDER: ".",
        DOMAIN: "http://localhost",
        DATABASE_URL: "sqlite://./db.sqlite3",
        HTTP_REQUEST_BLOCK_REGEX: "github\\.com",
    });
    t.after(() => server.stop());
    const read = async (path) => {
        const response = await boundedFetch(`${server.url}${path}`);
        assert.equal(response.status, 200, path);
        return response.text();
    };
    const settings = await read("/admin");
    const diagnostics = await read("/admin/diagnostics");
    assert.deepEqual(Object.keys(adminDiagnostics(diagnostics)).sort(), standaloneDiagnosticsKeys);

    // Digest each complete page so the fixtures don't duplicate the templates and form.
    const digest = (html) => createHash("sha256").update(html).digest("hex");
    matchesExpected(t, "admin-html", {
        settings: digest(settings),
        diagnostics: digest(normalizeAdminDiagnostics(diagnostics)),
    });
});

test("jobs that run", options, async (t) => {
    // By the third run of `last`, every other job that is registered with the same schedule has run as well
    const ran = async (last, env) => {
        const server = await Server.start(env);
        try {
            await until(`${last} has run`, () => runs(server, last) >= 3);
            return jobsThatRan(server);
        } finally {
            await server.stop();
        }
    };
    const expected = {
        "by default": await ran("SEND_PURGE_SCHEDULE", eagerJobs),
        "with ORG_EVENTS_ENABLED and EVENTS_DAYS_RETAIN": await ran("SEND_PURGE_SCHEDULE", { ...eagerJobs, ...WITH_EVENTS }),
    };
    matchesExpected(t, "jobs", expected);

    // Each on its own, with the other schedules empty: it runs on its own schedule, and the others don't run at all
    const probes = await Promise.allSettled(
        Object.keys(JOBS).map(async (job) => {
            assert.deepEqual(await ran(job, { ...eager([job]), ...WITH_EVENTS }), [job], `with only ${job}`);
        }),
    );
    // Only fail once all of them have cleaned up after themselves
    for (const { status, reason } of probes) if (status === "rejected") throw reason;
});

test("JOB_POLL_INTERVAL_MS=0 turns the jobs off, and they catch up once they are on", options, async () => {
    const server = await Server.start({ ...eagerJobs, JOB_POLL_INTERVAL_MS: "0" });
    try {
        assert.match(server.log, /Job scheduler disabled\./);
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        const { id } = await alice.ok("POST", "/api/sends", expiredSend);
        // Nothing tells that a job didn't run, so give it the time to: two of its schedules
        await new Promise((resolve) => setTimeout(resolve, 2_000));
        assert.deepEqual(jobsThatRan(server), []);
        assert.equal((await alice.call("GET", `/api/sends/${id}`)).status, 200);

        await server.restart(eagerJobs);
        await until("the Send is purged", async () => (await alice.call("GET", `/api/sends/${id}`)).status === 404);
    } finally {
        await server.stop();
    }
});

test("sessions and the vault outlive a restart", options, async () => {
    const server = await Server.start();
    try {
        const recorder = new Recorder(server);
        const alice = await signUp(recorder, "alice");
        await alice.ok("POST", "/api/folders", { name: encrypted("folder") });
        const sync = async () => normalize(await alice.ok("GET", "/api/sync"), recorder);
        const before = await sync();
        await server.restart();
        assert.deepEqual(await sync(), before);
        assert.equal((await alice.refresh()).status, 200);
    } finally {
        await server.stop();
    }
});
