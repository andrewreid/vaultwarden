// What depends on how the process is started: its configuration, its jobs, and what it keeps over a restart.
// These fixtures start their own servers, so they don't run against one that is already running.

import assert from "node:assert/strict";
import { test } from "node:test";

import { EXTERNAL_URL, Recorder, Server, encrypted, matchesExpected, normalize, signUp, until } from "./lib.mjs";

const options = { skip: EXTERNAL_URL && "needs to start the server itself" };

// What each job logs when it runs. The log is the only thing that all jobs have in common and that shows from the
// outside, so these have to follow when a message changes.
const JOBS = {
    SEND_PURGE_SCHEDULE: "Purging sends",
    TRASH_PURGE_SCHEDULE: "Purging trashed ciphers",
    INCOMPLETE_2FA_SCHEDULE: "Sending notifications for incomplete 2FA logins",
    EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE: "Start emergency_notification_reminder_job",
    EMERGENCY_REQUEST_TIMEOUT_SCHEDULE: "Start emergency_request_timeout_job",
    EVENT_CLEANUP_SCHEDULE: "Start events cleanup job",
    AUTH_REQUEST_PURGE_SCHEDULE: "Purging auth requests",
    DUO_CONTEXT_PURGE_SCHEDULE: "Purging Duo authentication contexts",
    PURGE_INCOMPLETE_SSO_AUTH: "Purging expired sso_auth",
    PURGE_SENDS_OTP: "Purging expired sends_otp",
};
// The message has to be all that follows the level
const runs = (server, job) => server.log.split(`[DEBUG] ${JOBS[job]}\n`).length - 1;
const jobsThatRan = (server) => Object.keys(JOBS).filter((job) => runs(server, job)).sort();

// Runs the given jobs each second, so that none has to be waited for, and no others
const eager = (jobs) => ({
    JOB_POLL_INTERVAL_MS: "50",
    ...Object.fromEntries(Object.keys(JOBS).map((job) => [job, jobs.includes(job) ? "* * * * * *" : ""])),
});
const eagerJobs = eager(Object.keys(JOBS));
const WITH_EVENTS = { ORG_EVENTS_ENABLED: "true", EVENTS_DAYS_RETAIN: "1" };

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
    await Promise.all(
        Object.keys(JOBS).map(async (job) => {
            assert.deepEqual(await ran(job, { ...eager([job]), ...WITH_EVENTS }), [job], `with only ${job}`);
        }),
    );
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
