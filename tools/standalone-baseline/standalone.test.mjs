// What depends on how the process is started: its configuration, its jobs, and what it keeps over a restart.
// These fixtures start their own servers, so they don't run against one that is already running.

import assert from "node:assert/strict";
import { test } from "node:test";

import { EXTERNAL_URL, Recorder, Server, encrypted, matchesExpected, normalize, signUp, until } from "./lib.mjs";

const options = { skip: EXTERNAL_URL && "needs to start the server itself" };

// Runs every job each second, so that none has to be waited for
const EVERY_SECOND = "* * * * * *";
const SCHEDULES = [
    "SEND_PURGE_SCHEDULE",
    "TRASH_PURGE_SCHEDULE",
    "INCOMPLETE_2FA_SCHEDULE",
    "EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE",
    "EMERGENCY_REQUEST_TIMEOUT_SCHEDULE",
    "EVENT_CLEANUP_SCHEDULE",
    "AUTH_REQUEST_PURGE_SCHEDULE",
    "DUO_CONTEXT_PURGE_SCHEDULE",
    "PURGE_INCOMPLETE_SSO_AUTH",
    "PURGE_SENDS_OTP",
];
const eagerJobs = { JOB_POLL_INTERVAL_MS: "50", ...Object.fromEntries(SCHEDULES.map((name) => [name, EVERY_SECOND])) };

// What each job logs when it runs
const JOBS = {
    "Purging sends": "SEND_PURGE_SCHEDULE",
    "Purging trashed ciphers": "TRASH_PURGE_SCHEDULE",
    "Sending notifications for incomplete 2FA logins": "INCOMPLETE_2FA_SCHEDULE",
    "Start emergency_notification_reminder_job": "EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE",
    "Start emergency_request_timeout_job": "EMERGENCY_REQUEST_TIMEOUT_SCHEDULE",
    "Start events cleanup job": "EVENT_CLEANUP_SCHEDULE",
    "Purging auth requests": "AUTH_REQUEST_PURGE_SCHEDULE",
    "Purging Duo authentication contexts": "DUO_CONTEXT_PURGE_SCHEDULE",
    "Purging expired sso_auth": "PURGE_INCOMPLETE_SSO_AUTH",
    "Purging expired sends_otp": "PURGE_SENDS_OTP",
};
const runs = (server, message) => server.log.split(message).length - 1;
const jobsThatRan = (server) =>
    Object.keys(JOBS)
        .filter((message) => runs(server, message))
        .map((message) => JOBS[message])
        .sort();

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
        const { body } = await recorder.call("admin", "GET", "/admin/diagnostics/config", {
            headers: { Accept: "application/json" },
        });
        // They depend on the address and the database. Their text is masked, but not its length.
        for (const key of ["database_url", "domain", "domain_origin", "sso_callback_path"]) delete body[key];
        const folder = body.data_folder;
        for (const [key, value] of Object.entries(body)) {
            if (typeof value === "string") body[key] = value.replaceAll(folder, "<data>");
        }
        matchesExpected(t, "configuration", body);
    } finally {
        await server.stop();
    }
});

test("jobs that run", options, async (t) => {
    // By the third run of a job, every other job that is registered with the same schedule has run as well
    const ran = async (env) => {
        const server = await Server.start({ ...eagerJobs, ...env });
        try {
            await until("the jobs have run", () => runs(server, "Purging sends") >= 3);
            return jobsThatRan(server);
        } finally {
            await server.stop();
        }
    };
    matchesExpected(t, "jobs", {
        "by default": await ran({}),
        "with ORG_EVENTS_ENABLED and EVENTS_DAYS_RETAIN": await ran({ ORG_EVENTS_ENABLED: "true", EVENTS_DAYS_RETAIN: "1" }),
        "with an empty TRASH_PURGE_SCHEDULE": await ran({ TRASH_PURGE_SCHEDULE: "" }),
    });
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
