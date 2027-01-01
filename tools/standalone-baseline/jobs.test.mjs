// What each scheduled job does to the database, the files and the mailbox of a user, and when it does so.
// See docs/ha/JOB-01-schedule-inventory.md.
//
// The server has no clock that can be set, so the rows get dates relative to the real one instead. Each is a few
// minutes before or after the moment that a job goes by, which is longer than a test may take. That only holds while
// the clock runs steadily, so a test during which it is set is inconclusive, and fails as such.

import assert from "node:assert/strict";
import { readdirSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import { insert, sql, timestamp } from "./database.mjs";
import { EAGER_PERIOD_MS, EAGER_POLL_MS, WITH_EVENTS, eager, jobsThatRan, runs } from "./jobs.mjs";
import { EXTERNAL_URL, Recorder, Server, encrypted, matchesExpected, normalize, signUp, until } from "./lib.mjs";
import { MailSink } from "./mail.mjs";

const options = { skip: EXTERNAL_URL && "needs to start the server itself", concurrency: 10 };
const fixture = (name, body) => test(name, options, (t) => withSteadyClock(() => body(t)));
const sleep = (duration) => new Promise((resolve) => setTimeout(resolve, duration));

const MINUTE = 60_000;
const DAY = 24 * 60 * MINUTE;
const MARGIN = 3 * MINUTE;
const ago = (duration) => timestamp(Date.now() - duration);

const REMINDER = "EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE";
const TIMEOUT = "EMERGENCY_REQUEST_TIMEOUT_SCHEDULE";
const INCOMPLETE_2FA = "INCOMPLETE_2FA_SCHEDULE";

// EmergencyAccessStatus
const INITIATED = 3;
const APPROVED = 4;

const SETTINGS = { ...WITH_EVENTS, TRASH_AUTO_DELETE_DAYS: "1" };
const optedOut = (jobs) => ({ ...eager(jobs), JOB_POLL_INTERVAL_MS: "0" });

// The scheduler starts before the server answers, and its first run is at most one period and one poll later. So this
// long after the server answers, a job that is on had five times the time it needs. Each fixture shows so: what has to
// stay undone for this long with the jobs off, has to be done within it once they are on.
const WINDOW = 5 * (EAGER_PERIOD_MS + EAGER_POLL_MS);

// Fails when the wall clock was set while `body` ran, whatever came of it, as the dates of the rows may be off then.
async function withSteadyClock(body) {
    const offset = () => Date.now() - performance.now();
    const before = offset();
    let step = 0;
    const sample = () => {
        if (Math.abs(offset() - before) > Math.abs(step)) step = offset() - before;
    };
    const timer = setInterval(sample, 100);
    let cause;
    try {
        await body();
    } catch (e) {
        cause = e;
    }
    clearInterval(timer);
    sample();
    if (Math.abs(step) > 500) throw new Error(`Inconclusive: the clock was set by ${Math.round(step)} ms`, { cause });
    if (cause) throw cause;
}

// A server with the jobs off, and where its mail goes once it is restarted with `mail.env`. Accounts are made without
// mail, as their registration and invitations would need it otherwise.
async function withServer(body) {
    const mail = await MailSink.start();
    try {
        const server = await Server.start({ ...optedOut([]), ...SETTINGS });
        try {
            const recorder = new Recorder(server);
            // The database may have rows of an earlier run
            const mails = () => mail.messages.filter(({ to }) => to.includes(recorder.suffix));
            await body({ server, recorder, mail, mails });
        } finally {
            await server.stop();
        }
    } finally {
        await mail.stop();
    }
}

// Gives the job the chance to go too far, or to repeat what it did. The log only shows that a run starts, so this is
// no proof that the earlier ones have ended: see `drained` for that.
async function runsAgain(server, job) {
    const before = runs(server, job);
    await until(`${job} has run again`, () => runs(server, job) >= before + 2);
}

// Runs the server as `turnOn` does, except for the poll interval
async function optOut({ server, mail, mails }, jobs) {
    await server.restart({ ...optedOut(jobs), ...SETTINGS, ...mail.env });
    assert.match(server.log, /Job scheduler disabled\./);
    await sleep(WINDOW);
    assert.deepEqual(jobsThatRan(server), []);
    assert.deepEqual(mails(), []);
}

// Runs the jobs, which have to do what `done` checks as soon as `optOut` expects them not to
async function turnOn({ server, mail }, jobs, description, done) {
    await server.restart({ ...eager(jobs), ...SETTINGS, ...mail.env });
    await until(description, done, WINDOW);
}

// The mails in a fixed order, without what differs between two runs
function recorded(mails, recorder) {
    const sorted = mails.toSorted((a, b) => `${a.to} ${a.subject}`.localeCompare(`${b.to} ${b.subject}`));
    return normalize(sorted, recorder).map((mail) => ({ ...mail, text: mail.text.replace(/^(\* Date: ).+$/m, "$1<date>") }));
}

// The rows are dated as a whole: each date is one that the server could have written, given the others.

const addSend = ({ alice }, extra) =>
    alice.ok("POST", `/api/sends${extra ? "/file/v2" : ""}`, {
        type: 0,
        authType: 2,
        key: encrypted("Send key"),
        name: encrypted("Send"),
        text: { text: encrypted("text"), hidden: false },
        deletionDate: new Date(Date.now() + DAY).toISOString(),
        disabled: false,
        ...extra,
    });

// A Send is made an hour before its deletion, the least that the clients offer
const expireSend = (server, id, time) =>
    sql(
        server,
        `UPDATE sends SET creation_date = '${timestamp(time - 60 * MINUTE)}', revision_date = '${timestamp(time - 60 * MINUTE)}',
        deletion_date = '${timestamp(time)}' WHERE uuid = '${id}'`,
    );

const addIncompleteLogin = async ({ server, alice }, time) => {
    const device_uuid = crypto.randomUUID();
    const { id } = await alice.ok("GET", "/api/accounts/profile");
    await insert(server, "twofactor_incomplete", {
        user_uuid: id,
        device_uuid,
        device_name: "synthetic device",
        device_type: 9,
        login_time: timestamp(time),
        ip_address: "192.0.2.1",
    });
    return device_uuid;
};

// For each job that removes rows: how old those have to be, and how to add one with the given date. `add` returns what
// is in the column `id`.
const CLEANUPS = {
    SEND_PURGE_SCHEDULE: {
        table: "sends",
        id: "uuid",
        age: 0,
        files: "sends",
        async add(context, time) {
            const fileName = encrypted("Send file name");
            const { url, sendResponse } = await addSend(context, { type: 1, text: null, file: { fileName }, fileLength: 4 });
            assert.equal((await context.alice.upload(`/api${url}`, fileName, "file")).status, 200);
            await expireSend(context.server, sendResponse.id, time);
            return sendResponse.id;
        },
        // The deletion is logged as done by the server (22), once
        async verify({ server }, due) {
            const deletions = `SELECT device_type FROM event WHERE event_type = 2509 AND send_uuid = '${due}'`;
            assert.deepEqual(await sql(server, deletions), ["22"]);
        },
    },
    TRASH_PURGE_SCHEDULE: {
        table: "ciphers",
        id: "uuid",
        age: DAY,
        files: "attachments",
        async add({ server, alice }, time) {
            const { id } = await alice.ok("POST", "/api/ciphers", { type: 2, name: encrypted("note"), secureNote: { type: 0 } });
            const fileName = encrypted("attachment name");
            const attachment = { key: encrypted("attachment key"), fileName, fileSize: 4 };
            const { url } = await alice.ok("POST", `/api/ciphers/${id}/attachment/v2`, attachment);
            assert.equal((await alice.upload(`/api${url}`, fileName, "file")).status, 200);
            await alice.ok("PUT", `/api/ciphers/${id}/delete`);
            const dates = `created_at = '${timestamp(time - MINUTE)}', updated_at = '${timestamp(time)}', deleted_at = '${timestamp(time)}'`;
            await sql(server, `UPDATE ciphers SET ${dates} WHERE uuid = '${id}'`);
            return id;
        },
    },
    [INCOMPLETE_2FA]: {
        table: "twofactor_incomplete",
        id: "device_uuid",
        age: 3 * MINUTE,
        add: addIncompleteLogin,
        mail: "jobs.mail.incomplete-2fa",
    },
    AUTH_REQUEST_PURGE_SCHEDULE: {
        table: "auth_requests",
        id: "uuid",
        age: 15 * MINUTE,
        async add({ server, recorder, alice }, time) {
            const { body } = await recorder.call("anyone", "POST", "/api/auth-requests", {
                json: {
                    email: alice.account.email,
                    deviceIdentifier: alice.id,
                    publicKey: "a2V5",
                    accessCode: "synthetic code",
                    type: 0,
                },
            });
            await sql(server, `UPDATE auth_requests SET creation_date = '${timestamp(time)}' WHERE uuid = '${body.id}'`);
            return body.id;
        },
    },
    DUO_CONTEXT_PURGE_SCHEDULE: {
        table: "twofactor_duo_ctx",
        id: "state",
        age: 0,
        async add({ server, alice }, time) {
            const state = crypto.randomUUID();
            const exp = Math.floor(time / 1000);
            await insert(server, "twofactor_duo_ctx", { state, user_email: alice.account.email, nonce: "synthetic", exp });
            return state;
        },
    },
    EVENT_CLEANUP_SCHEDULE: {
        table: "event",
        id: "uuid",
        age: DAY,
        // A client reports the export of a vault itself, with the date
        async add({ server, alice, events = [] }, time) {
            await alice.ok("POST", "/events/collect", [{ type: 1007, date: new Date(time).toISOString() }]);
            const { id } = await alice.ok("GET", "/api/accounts/profile");
            const all = await sql(server, `SELECT uuid FROM event WHERE event_type = 1007 AND user_uuid = '${id}'`);
            return all.find((uuid) => !events.includes(uuid));
        },
    },
    PURGE_INCOMPLETE_SSO_AUTH: {
        table: "sso_auth",
        id: "state",
        age: 10 * MINUTE,
        async add({ server }, time) {
            const state = crypto.randomUUID();
            await insert(server, "sso_auth", {
                state,
                client_challenge: "synthetic",
                nonce: "synthetic",
                redirect_uri: "https://baseline.example",
                code_response: "synthetic",
                created_at: timestamp(time),
                // When the provider answered, which has to be within ten minutes. The job doesn't go by this one.
                updated_at: timestamp(time + 5 * MINUTE),
            });
            return state;
        },
    },
    PURGE_SENDS_OTP: {
        table: "sends_otp",
        id: "email",
        age: 0,
        async add(context, time) {
            context.send ??= (await addSend(context)).id;
            const email = `${crypto.randomUUID()}@baseline.example`;
            await insert(context.server, "sends_otp", {
                send_uuid: context.send,
                email,
                code: "123456",
                // As `SendOTP::new` does
                creation_date: timestamp(time - 5 * MINUTE),
                revision_date: timestamp(time - 5 * MINUTE),
                expiration_date: timestamp(time),
            });
            return email;
        },
    },
};

fixture("cleanup jobs remove what is due and nothing else", async (t) => {
    await Promise.all(
        Object.entries(CLEANUPS).map(([job, { table, id, age, files, add, mail: expectedMail, verify }]) =>
            t.test(job, () =>
                withServer(async (context) => {
                    const { server, recorder, mails } = context;
                    context.alice = await signUp(recorder, "alice");
                    const due = await add(context, Date.now() - age - MARGIN);
                    const kept = await add({ ...context, events: [due] }, Date.now() - age + MARGIN);
                    const left = async () =>
                        (await sql(server, `SELECT ${id} FROM ${table} WHERE ${id} IN ('${due}', '${kept}')`)).sort();
                    // The names of the folders that have files, which are the ids of what the files belong to
                    const stored = () =>
                        readdirSync(join(server.dataFolder, files), { recursive: true, withFileTypes: true })
                            .filter((entry) => entry.isFile())
                            .map(({ parentPath }) => parentPath.split("/").at(-1))
                            .sort();

                    await optOut(context, [job]);
                    assert.deepEqual(await left(), [due, kept].sort());
                    if (files) assert.deepEqual(stored(), [due, kept].sort());

                    await turnOn(context, [job], `${job} removes what is due`, async () => !(await left()).includes(due));
                    await runsAgain(server, job);
                    assert.deepEqual(await left(), [kept]);
                    if (files) assert.deepEqual(stored(), [kept]);
                    if (expectedMail) matchesExpected(t, expectedMail, recorded(mails(), recorder));
                    else assert.deepEqual(mails(), []);
                    await verify?.(context, due);
                }),
            ),
        ),
    );
});

// A confirmed emergency contact who requested access `initiated` ago. Requesting it counts as the last notification.
async function requestAccess({ server, recorder, bob }, name, { type = 0, waitTimeDays = 7, initiated, notified = initiated }) {
    const grantor = await signUp(recorder, name);
    await grantor.ok("POST", "/api/emergency-access/invite", { email: bob.account.email, type, waitTimeDays });
    const { data } = await grantor.ok("GET", "/api/emergency-access/trusted");
    const path = `/api/emergency-access/${data[0].id}`;
    await grantor.ok("POST", `${path}/confirm`, { key: encrypted(`${name}'s key for bob`) });
    await bob.ok("POST", `${path}/initiate`);
    await sql(
        server,
        `UPDATE emergency_access SET created_at = '${ago(initiated + DAY)}', recovery_initiated_at = '${ago(initiated)}',
        last_notification_at = '${ago(notified)}', updated_at = '${ago(notified)}' WHERE uuid = '${data[0].id}'`,
    );
    return path;
}

// Adds a request that both emergency jobs log and skip, as its wait is out of bounds, and that they come to last. So
// each run tells when it has dealt with all others.
async function addSentinel(context) {
    const { server, bob } = context;
    const { id } = await bob.ok("GET", "/api/accounts/profile");
    context.sentinel = `ffffffff-ffff-4fff-bfff-${id.slice(-12)}`;
    await insert(server, "emergency_access", {
        uuid: context.sentinel,
        grantor_uuid: id,
        atype: 0,
        status: INITIATED,
        wait_time_days: 0,
        recovery_initiated_at: ago(0),
        updated_at: ago(0),
        created_at: ago(0),
    });
    // The jobs don't ask for an order. SQLite has that of insertion, and MySQL that of the id. PostgreSQL has one on disk.
    if (process.env.VW_BASELINE_DATABASE_URL?.startsWith("postgresql:")) {
        await sql(server, "CLUSTER emergency_access USING emergency_access_pkey");
    }
    const order = await sql(server, `SELECT uuid FROM emergency_access WHERE status = ${INITIATED} AND recovery_initiated_at IS NOT NULL`);
    // Those of earlier tests may come after it
    assert.ok(order.slice(order.indexOf(context.sentinel)).every((uuid) => uuid.startsWith("ffffffff-")), `${order}`);
}

// Until all runs of an emergency job that have started have ended, at least one of which started just now
async function drained({ server, sentinel }, job) {
    const skipped = job === REMINDER ? "Invalid deadline for emergency access" : "Failed to check if recovery is allowed for";
    const before = runs(server, job);
    await until(`every run of ${job} has ended`, () => {
        const started = runs(server, job);
        return started > before && server.log.split(`${skipped} '${sentinel}'`).length - 1 === started;
    });
}

// The status of each request, by the name of who it asks
async function statuses(bob) {
    const { data } = await bob.ok("GET", "/api/emergency-access/granted");
    return Object.fromEntries(data.map(({ name, status }) => [name, status]));
}

const DUE_FOR_REMINDER = { initiated: 6 * DAY + MARGIN };
// Without a reminder, so that only the deadline can keep it from getting one
const PAST_DEADLINE = { initiated: 7 * DAY + MARGIN };

fixture("emergency access requests get one reminder, and are granted at their deadline", async (t) => {
    await withServer(async (context) => {
        const { recorder, mails } = context;
        const bob = (context.bob = await signUp(recorder, "bob"));
        const requests = {
            "reminder-view": DUE_FOR_REMINDER,
            "reminder-takeover": { ...DUE_FOR_REMINDER, type: 1 },
            "before-last-day": { initiated: 6 * DAY - MARGIN },
            "already-reminded": { initiated: 7 * DAY - MARGIN, notified: DAY - 2 * MARGIN },
            // Requesting access counts as a notification, and this one's deadline comes before the next
            "one-day-wait": { waitTimeDays: 1, initiated: DAY - MARGIN },
            "past-view": PAST_DEADLINE,
            "past-takeover": { ...PAST_DEADLINE, type: 1 },
        };
        const names = Object.keys(requests);
        const paths = await Promise.all(names.map((name) => requestAccess(context, name, requests[name])));
        const path = Object.fromEntries(names.map((name, i) => [name, paths[i]]));
        const access = async (name) => (await bob.call("POST", `${path[name]}/${requests[name].type ? "takeover" : "view"}`)).status;
        const waiting = Object.fromEntries(names.map((name) => [name, INITIATED]));
        await addSentinel(context);

        await optOut(context, [REMINDER, TIMEOUT]);
        assert.deepEqual(await statuses(bob), waiting);
        assert.equal(await access("past-view"), 400);
        assert.equal(await access("past-takeover"), 400);

        await turnOn(context, [REMINDER], "the reminders are sent", () => mails().length >= 2);
        await drained(context, REMINDER);
        const reminders = mails();
        assert.deepEqual(await statuses(bob), waiting);

        await turnOn(context, [TIMEOUT], "the grants are sent", () => mails().length >= reminders.length + 4);
        await drained(context, TIMEOUT);
        assert.deepEqual(await statuses(bob), { ...waiting, "past-view": APPROVED, "past-takeover": APPROVED });
        assert.equal(await access("past-view"), 200);
        assert.equal(await access("past-takeover"), 200);
        assert.equal(await access("already-reminded"), 400);
        matchesExpected(t, "jobs.mail.emergency", {
            reminders: recorded(reminders, recorder),
            grants: recorded(mails().slice(reminders.length), recorder),
        });
    });
});

const MAIL_JOBS = [INCOMPLETE_2FA, REMINDER, TIMEOUT];

// How many mails were submitted of each kind, and to whom
function count(mails) {
    const to = (pattern) => {
        const counts = {};
        for (const mail of mails) if (pattern.test(mail.subject)) counts[mail.to] = (counts[mail.to] ?? 0) + 1;
        return Object.values(counts).sort();
    };
    return { incomplete: to(/^Incomplete Two-Step/), reminders: to(/ is pending$/), grantors: to(/ granted$/), grantees: to(/ approved$/) };
}
const sum = (counts) => counts.reduce((a, b) => a + b, 0);

fixture("a run doesn't wait for the one before it", async () => {
    await withServer(async (context) => {
        const { server, recorder, mail, mails } = context;
        context.bob = await signUp(recorder, "bob");
        context.alice = await signUp(recorder, "alice");
        await addIncompleteLogin(context, Date.now() - DAY);
        await requestAccess(context, "reminder-1", DUE_FOR_REMINDER);
        await requestAccess(context, "reminder-2", DUE_FOR_REMINDER);
        await requestAccess(context, "past-1", PAST_DEADLINE);
        await requestAccess(context, "past-2", PAST_DEADLINE);
        await addSentinel(context);

        // Each run is held up by its first mail, so two mails are from two runs
        const release = mail.hold();
        await server.restart({ ...eager(MAIL_JOBS), ...mail.env });
        await until("a second run of each job sends mail", () => {
            const { incomplete, reminders, grantors } = count(mails());
            return sum(incomplete) >= 2 && sum(reminders) >= 2 && sum(grantors) >= 2;
        });
        release();
        await drained(context, REMINDER);
        await drained(context, TIMEOUT);

        const { incomplete, reminders, grantors, grantees } = count(mails());
        // The login is only forgotten after its mail is sent, so each run that started before that has sent one
        assert.ok(incomplete[0] >= 2, `${incomplete[0]} mails about one login`);
        // One of the runs had read a request before the other noted its reminder, and sends another. Whether that happens
        // to one request or to both depends on how the writes of the runs interleave.
        assert.equal(reminders.length, 2);
        assert.ok(reminders.at(-1) >= 2, `${reminders} mails about the reminders`);
        // However they do, only one run gets to change the status, and only that one sends mail
        assert.deepEqual({ grantors, grantees }, { grantors: [1, 1], grantees: [2] });
        assert.deepEqual(await statuses(context.bob), {
            "reminder-1": INITIATED,
            "reminder-2": INITIATED,
            "past-1": APPROVED,
            "past-2": APPROVED,
        });
    });
});

fixture("only the mail about an incomplete login is tried again when it is refused", async () => {
    await withServer(async (context) => {
        const { server, recorder, mail, mails } = context;
        context.bob = await signUp(recorder, "bob");
        context.alice = await signUp(recorder, "alice");
        const login = await addIncompleteLogin(context, Date.now() - DAY);
        const logins = () => sql(server, `SELECT device_uuid FROM twofactor_incomplete WHERE device_uuid = '${login}'`);
        await requestAccess(context, "reminder", DUE_FOR_REMINDER);
        await requestAccess(context, "past", PAST_DEADLINE);
        await addSentinel(context);
        const once = { reminders: [1], grantors: [1], grantees: [1] };
        const emergency = () => {
            const { incomplete: _, ...others } = count(mails());
            return others;
        };

        mail.refuse = true;
        await server.restart({ ...eager(MAIL_JOBS), ...mail.env });
        await until("each mail is refused", () => {
            const { incomplete, reminders, grantees } = count(mails());
            return sum(incomplete) >= 2 && sum(reminders) >= 1 && sum(grantees) >= 1;
        });
        await drained(context, REMINDER);
        await drained(context, TIMEOUT);
        assert.deepEqual(emergency(), once);
        assert.deepEqual(await logins(), [login]);
        assert.deepEqual(await statuses(context.bob), { reminder: INITIATED, past: APPROVED });

        mail.refuse = false;
        await until("the login is reported", async () => !(await logins()).length);
        await drained(context, REMINDER);
        await drained(context, TIMEOUT);
        assert.deepEqual(emergency(), once);
    });
});

fixture("when jobs run", async (t) => {
    await Promise.all([
        t.test("schedules are in UTC, whatever the timezone of the server", async () => {
            // This hour and the next, in case it ends during the test
            const from = (date) => `* * ${date.getUTCHours()},${(date.getUTCHours() + 1) % 24} * * *`;
            const server = await Server.start({
                ...eager([]),
                // Twelve hours ahead, despite the sign
                TZ: "Etc/GMT-12",
                AUTH_REQUEST_PURGE_SCHEDULE: from(new Date()),
                DUO_CONTEXT_PURGE_SCHEDULE: from(new Date(Date.now() + DAY / 2)),
            });
            try {
                await until("the schedule in UTC has run", () => runs(server, "AUTH_REQUEST_PURGE_SCHEDULE") >= 3);
                assert.deepEqual(jobsThatRan(server), ["AUTH_REQUEST_PURGE_SCHEDULE"]);
            } finally {
                await server.stop();
            }
        }),
        t.test("nothing runs at the start, and what is missed between two polls runs once", () =>
            withServer(async (context) => {
                const { server, recorder } = context;
                context.alice = await signUp(recorder, "alice");
                const { id } = await addSend(context);
                await expireSend(server, id, Date.now() - MARGIN);
                // What the job did between two moments: it has to be seen before `to`, or it may have done more since
                const observe = async (from, to) => {
                    await sleep(from - performance.now());
                    const seen = { runs: runs(server, "SEND_PURGE_SCHEDULE"), left: await sql(server, `SELECT uuid FROM sends WHERE uuid = '${id}'`) };
                    if (performance.now() >= to) throw new Error("Inconclusive: the server or this test was too slow");
                    return seen;
                };

                // The schedule is due six times in each interval
                const interval = 6_000;
                const launched = performance.now();
                await server.restart({ ...eager(["SEND_PURGE_SCHEDULE"]), ...SETTINGS, JOB_POLL_INTERVAL_MS: String(interval) });
                const ready = performance.now();
                // The first tick was between these two, and each other one is an interval after the one before it
                assert.deepEqual(await observe(ready + interval / 2, launched + interval), { runs: 0, left: [id] });
                assert.deepEqual(await observe(ready + interval * 1.5, launched + interval * 2), { runs: 1, left: [] });
            }),
        ),
    ]);
});
