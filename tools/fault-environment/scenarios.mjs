import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { Hub, PASSWORD_HASH, Recorder, encrypted, until } from "../standalone-baseline/lib.mjs";
import { Lab } from "./lab.mjs";
import { ReconciliationFailure, UnverifiedLedger, reconcile } from "./ledger.mjs";

const acknowledged = "acknowledged-and-present";
const exec = promisify(execFile);
const absent = "rejected-and-absent";
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const presence = (exists) => exists ? "present" : "absent";
const sqlLiteral = (value) => "'" + value.replaceAll("'", "''") + "'";

function expectStatus(answer, status, operation) {
    assert.equal(answer.status, status, operation);
    return answer.body;
}

// Registration's first POST only returns a token in this lab (SIGNUPS_VERIFY=false).
// The account and device writes use the same ledger as the scenario mutations.
class Enrollment extends Recorder {
    constructor(lab, replica, ledger) {
        super(lab.server(replica));
        Object.assign(this, { replica, ledger });
    }

    call(actor, method, path, options) {
        const send = () => super.call(actor, method, path, options);
        if (path === "/identity/accounts/register/finish") {
            return this.ledger.attempt(this.replica, { kind: "user", email: options.json.email, actor }, send);
        }
        if (path === "/identity/connect/token") {
            const effect = { kind: "device", device: options.form.deviceIdentifier, email: options.form.username, actor };
            return this.ledger.attempt(this.replica, effect, send);
        }
        assert.equal(path, "/identity/accounts/register/send-verification-email");
        return send();
    }
}

test("two-replica fault environment", { timeout: 420_000 }, async (t) => {
    const lab = new Lab();
    const onTerm = () => void lab.close().finally(() => process.exit(143));
    const onInt = () => void lab.close().finally(() => process.exit(130));
    process.once("SIGTERM", onTerm);
    process.once("SIGINT", onInt);
    t.after(async () => {
        await lab.close();
        process.off("SIGTERM", onTerm);
        process.off("SIGINT", onInt);
    });
    if (lab.keepEvidence) t.diagnostic(`Evidence in ${lab.evidence}`);
    await lab.start();

    const enrollment = lab.ledger("enrollment");
    const a = new Enrollment(lab, "A", enrollment);
    const b = new Enrollment(lab, "B", enrollment);
    const editor = a.device(a.account("fault-editor"), "editor");
    const mobile = b.device(editor.account, "mobile");
    await editor.register();
    expectStatus(await editor.login(), 200, "web login");
    const mobileLogin = await mobile.tokenRequest({
        grant_type: "password", username: editor.account.email, password: PASSWORD_HASH, scope: "api offline_access",
        client_id: "mobile", deviceType: "0", deviceIdentifier: mobile.id, deviceName: mobile.name,
    });
    mobile.token = expectStatus(mobileLogin, 200, "mobile login").access_token;
    const auth = { token: editor.token };

    function mutate(ledger, replica, effect, method, path, options = {}, witness) {
        const actor = options.token === mobile.token ? "mobile" : "editor";
        return ledger.attempt(replica, { actor, ...effect }, () => lab.call(replica, method, path, {
            ...auth, ...options,
        }), witness);
    }

    async function registerPush(ledger) {
        const answer = await mutate(ledger, "B", { kind: "push-device", device: mobile.id }, "PUT",
            `/api/devices/identifier/${mobile.id}/token`, { token: mobile.token, json: { pushToken: "fixture-device-token" } });
        expectStatus(answer, 200, "device push registration");
        assert.ok(lab.push.submissions.some(({ path, mode }) => path === "/identity/connect/token" && mode === "ok"));
        assert.ok(lab.push.submissions.some(({ path, mode }) => path === "/relay/push/register" && mode === "ok"));
    }

    function createCipher(ledger, replica, marker = randomUUID()) {
        const effect = { kind: "cipher", marker };
        const json = { type: 2, name: encrypted(marker), notes: null, favorite: false, secureNote: { type: 0 } };
        return mutate(ledger, replica, effect, "POST", "/api/ciphers", { json },
            ({ id, revisionDate }) => ({ id, revisionDate }));
    }

    async function sync(replica) {
        return expectStatus(await lab.call(replica, "GET", "/api/sync", auth), 200, `sync through ${replica}`);
    }

    async function fileRead(effect, replica) {
        const meta = expectStatus(await lab.call(replica, "GET", `/api/ciphers/${effect.cipher}/attachment/${effect.attachment}`, auth),
            200, "read attachment metadata");
        const url = new URL(meta.url);
        if (lab.s3) assert.equal(url.origin, lab.s3.endpoint);
        else {
            assert.equal(url.origin, lab.server("A").url);
            return fetch(lab.server(replica).url + url.pathname + url.search, { signal: AbortSignal.timeout(5_000) });
        }
        return fetch(url, { signal: AbortSignal.timeout(5_000) });
    }

    async function probe(effect, witness, replica = "B") {
        switch (effect.kind) {
            case "cipher": {
                const ciphers = (await sync(replica)).ciphers.filter(({ name }) => name === encrypted(effect.marker));
                if (!ciphers.length) return "absent";
                return ciphers.length === 1 && (!witness.id ||
                    (ciphers[0].id === witness.id && ciphers[0].revisionDate === witness.revisionDate)) ? "present" : "partial";
            }
            case "user":
                return presence(await lab.db.sql(`SELECT 1 FROM users WHERE email = ${sqlLiteral(effect.email)}`) === "1");
            case "device":
            case "push-device": {
                const tokenCheck = effect.kind === "push-device" ? " AND push_uuid IS NOT NULL AND push_token IS NOT NULL"
                    : ` AND user_uuid IN (SELECT uuid FROM users WHERE email = ${sqlLiteral(effect.email)})`;
                return presence(await lab.db.sql(`SELECT 1 FROM devices WHERE uuid = ${sqlLiteral(effect.device)}${tokenCheck}`) === "1");
            }
            case "attachment-metadata": {
                const rows = await lab.db.sql(`SELECT id FROM attachments WHERE cipher_uuid = ${sqlLiteral(effect.cipher)}
                    AND file_name = ${sqlLiteral(encrypted(effect.marker))}`);
                if (!rows) return "absent";
                return rows === (witness.id ?? rows.split("\n")[0]) ? "present" : "partial";
            }
            case "attachment-bytes": {
                const response = await fileRead(effect, replica);
                const bytes = Buffer.from(await response.arrayBuffer());
                if (response.status === 404) return "absent";
                assert.equal(response.status, 200, "unexpected attachment download response");
                return sha256(bytes) === effect.sha256 ? "present" : "partial";
            }
            case "signup-policy":
                return presence(await signupDisabled(replica));
            default: throw new Error(`Unknown effect ${effect.kind}`);
        }
    }

    async function signupDisabled(replica) {
        const body = expectStatus(await lab.call(replica, "GET", "/api/config"), 200, "read signup policy");
        return body.settings.disableUserRegistration;
    }

    async function verify(name, ledger, expected, replica) {
        const report = await reconcile(ledger.path, (effect, witness) => probe(effect, witness, replica));
        lab.event("reconciled", { name, replica: replica ?? "B", ...report });
        assert.deepEqual(report.results.map(({ classification }) => classification), expected, name);
        return report;
    }

    const completed = [];
    async function record(name, ledger, expected) {
        ledger.seal();
        await verify(name, ledger, expected);
        completed.push({ name, ledger, expected });
    }

    await registerPush(enrollment);
    await record("enrollment", enrollment, Array(4).fill(acknowledged));

    await t.test("write via A, read via B, detect deleted acknowledgement and ledger gaps", async () => {
        for (const replica of ["A", "B"]) {
            await exec(process.execPath, ["--test", "--test-name-pattern=^server information$",
                join(import.meta.dirname, "../standalone-baseline/api.test.mjs")], {
                env: { ...process.env, VW_BASELINE_URL: lab.server(replica).url, VW_BASELINE_DOMAIN: lab.server("A").url },
                timeout: 20_000,
            });
        }
        lab.event("baseline-fixture", { name: "server information", replicas: ["A", "B"] });

        const ledger = lab.ledger("cross-replica");
        const { id, revisionDate } = expectStatus(await createCipher(ledger, "A"), 200, "create cipher on A");
        const found = expectStatus(await lab.call("B", "GET", `/api/ciphers/${id}`, auth), 200, "read cipher on B");
        assert.equal(found.revisionDate, revisionDate);
        await record("cross-replica", ledger, [acknowledged]);

        const loss = lab.ledger("deliberate-loss");
        const lost = expectStatus(await createCipher(loss, "A"), 200, "create deliberate loss control");
        loss.seal();
        assert.equal(await lab.db.sql(`DELETE FROM ciphers WHERE uuid = ${sqlLiteral(lost.id)} RETURNING uuid`), lost.id);
        await assert.rejects(() => reconcile(loss.path, probe), (e) => {
            assert.ok(e instanceof ReconciliationFailure);
            assert.equal(e.report.results[0].classification, "acknowledged-and-LOST");
            lab.event("deliberate-loss-detected", e.report);
            return true;
        });

        const good = readFileSync(ledger.path, "utf8").trimEnd().split("\n");
        for (const missing of ["attempt", "response", "sealed"]) {
            const path = join(lab.evidence, `deliberate-gap-${missing}.ndjson`);
            writeFileSync(path, good.filter((line) => JSON.parse(line).event !== missing).join("\n") + "\n", { mode: 0o600 });
            await assert.rejects(() => reconcile(path, probe), UnverifiedLedger);
            lab.event("deliberate-gap-detected", { missing });
        }
    });

    await t.test("kill A while a committed mutation is waiting for push, then restart A", async () => {
        const ledger = lab.ledger("kill-a");
        expectStatus(await createCipher(ledger, "A"), 200, "pre-fault write on A");
        const start = lab.push.submissions.length;
        lab.serviceFault("push", "hang");
        const pending = createCipher(ledger, "A");
        try {
            await until("A submits push after its commit", () => lab.push.submissions.slice(start)
                .some(({ path, mode }) => path === "/relay/push/send" && mode === "hang"), 5_000);
            await lab.replicaFault("A", "kill");
            assert.equal((await pending).outcome, "ambiguous-no-response");
        } finally {
            lab.serviceFault("push", "ok");
            await pending;
        }
        expectStatus(await createCipher(ledger, "B"), 200, "write on surviving B");
        await lab.replicaFault("A", "restart");
        expectStatus(await createCipher(ledger, "A"), 200, "write on restarted A");
        await record("kill-a", ledger, [acknowledged, "ambiguous-present", acknowledged, acknowledged]);
        await verify("kill-a-through-restarted-A", ledger, [acknowledged, "ambiguous-present", acknowledged, acknowledged], "A");
    });

    await t.test("restart PostgreSQL while both pools have blocked mutations", async () => {
        const ledger = lab.ledger("postgres-restart");
        for (const replica of ["A", "B"]) expectStatus(await createCipher(ledger, replica), 200, "before database restart");
        const blocker = lab.db.sql("BEGIN; LOCK TABLE ciphers IN SHARE MODE; SELECT pg_sleep(40); COMMIT;",
            { application: "fault-lock", timeout: 45_000 }).then(() => false, () => true);
        await until("the table lock is held", async () => await lab.db.sql(
            "SELECT 1 FROM pg_stat_activity WHERE application_name = 'fault-lock' AND wait_event = 'PgSleep'") === "1");
        const pending = ["A", "B"].map((replica) => createCipher(ledger, replica));
        try {
            await until("both replica writes wait for the table lock", async () => await lab.db.sql(
                "SELECT count(DISTINCT application_name) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B') AND wait_event_type = 'Lock'") === "2");
            lab.event("postgres-stop", { blockedReplicas: ["A", "B"] });
            await lab.db.stop();
            assert.equal(await blocker, true, "the lock holder lost its connection");
            const interrupted = await Promise.all(pending);
            for (const answer of interrupted) assert.notEqual(answer.outcome, "acknowledged");
            const down = await Promise.all(["A", "B"].map((replica) => lab.call(replica, "GET", "/api/sync", auth)));
            assert.ok(down.every(({ status }) => status >= 400), "both database-backed probes fail during the outage");

            await lab.db.restart();
            lab.event("postgres-restarted");
            await Promise.all(["A", "B"].map(async (replica, index) => {
                const start = performance.now();
                const statuses = [down[index].status];
                await until(`${replica} pool serves sync again`, async () => {
                    const { status } = await lab.call(replica, "GET", "/api/sync", auth, { signal: AbortSignal.timeout(6_000) });
                    statuses.push(status);
                    return status === 200;
                }, 12_000);
                lab.event("pool-recovered", { replica, statuses, msSinceProbeStart: Math.round(performance.now() - start),
                    interruptedStatus: interrupted[index].status, interruptedOutcome: interrupted[index].outcome });
            }));
            for (const replica of ["A", "B"]) expectStatus(await createCipher(ledger, replica), 200, "after database restart");
            const expected = interrupted.map(({ outcome }) => outcome === "rejected" ? absent : "ambiguous-absent");
            await record("postgres-restart", ledger, [acknowledged, acknowledged, ...expected, acknowledged, acknowledged]);
        } finally {
            // The timed lock session is also terminated by lab teardown if the drill fails before the stop.
            await Promise.allSettled(pending);
        }
    });

    await t.test("mail rejection, push failure and a file write fault leave distinguishable effects", async () => {
        const ledger = lab.ledger("service-faults");
        const invite = (name) => {
            const { email } = a.account(name);
            return mutate(ledger, "A", { kind: "user", email, actor: "admin" }, "POST", "/admin/invite", { json: { email } });
        };
        const mailStart = lab.smtp.submissions.length;
        expectStatus(await invite("mail-ok"), 200, "SMTP accepted the control invite");
        lab.serviceFault("smtp", "fail");
        try {
            expectStatus(await invite("mail-fail"), 500, "failed SMTP rejects invite before user insert");
        } finally {
            lab.serviceFault("smtp", "ok");
        }
        assert.deepEqual(lab.smtp.submissions.slice(mailStart).map(({ mode }) => mode), ["ok", "fail"]);

        lab.serviceFault("push", "fail");
        let cipher;
        try {
            cipher = expectStatus(await createCipher(ledger, "A"), 200, "cipher create succeeds despite failed push");
            assert.ok(lab.push.submissions.some(({ item, mode }) => item === cipher.id && mode === "fail"));
        } finally {
            lab.serviceFault("push", "ok");
        }

        async function reserve(content) {
            const marker = randomUUID();
            const effect = { kind: "attachment-metadata", cipher: cipher.id, marker };
            const result = await mutate(ledger, "A", effect, "POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
                json: { key: encrypted("attachment key"), fileName: encrypted(marker), fileSize: content.length },
            }, ({ attachmentId }) => ({ id: attachmentId }));
            const body = expectStatus(result, 200, "attachment reservation");
            return { kind: "attachment-bytes", cipher: cipher.id, attachment: body.attachmentId, sha256: sha256(content) };
        }

        function upload(effect, content) {
            const multipart = new FormData();
            multipart.append("data", new Blob([content]), "fixture-file");
            return mutate(ledger, "B", effect, "POST", `/api/ciphers/${effect.cipher}/attachment/${effect.attachment}`, { multipart });
        }

        const content = "synthetic encrypted attachment";
        const failed = await reserve(content);
        if (lab.s3) lab.serviceFault("s3", "fail");
        else lab.blockLocalAttachment(cipher.id);
        let failure;
        try {
            failure = await upload(failed, content);
            assert.ok(failure.status >= 400, "the upload reports a storage failure");
            if (lab.s3) assert.ok(lab.s3.submissions.some(({ key, method, mode }) =>
                key.endsWith(failed.attachment) && method === "PUT" && mode === "fail"));
        } finally {
            if (lab.s3) lab.serviceFault("s3", "ok");
            else lab.unblockLocalAttachment();
        }
        const stored = await reserve(content);
        expectStatus(await upload(stored, content), 200, "B uploads a file reserved on A");
        assert.equal(await probe(stored, {}, "A"), "present", "A downloads bytes written through B");
        lab.event("service-effects", { smtpAccepted: 1, smtpRejected: 1, pushRejected: 1,
            attachmentMetadataRetained: true, uploadFailureStatus: failure.status, storage: lab.s3 ? "s3" : "local" });
        await record("service-faults", ledger, [acknowledged, absent, acknowledged, acknowledged, absent, acknowledged, acknowledged]);
    });

    await t.test("a live B socket misses A's event today (BUS-04)", async (t) => {
        const ledger = lab.ledger("notifications");
        const hub = (replica, token) => Hub.connect(t, `${lab.server(replica).url}/notifications/hub?access_token=${token}`);
        const [onA, onB] = await Promise.all([hub("A", editor.token), hub("B", mobile.token)]);
        const aCipher = expectStatus(await createCipher(ledger, "A"), 200, "notification origin");
        const bCipher = expectStatus(await createCipher(ledger, "B"), 200, "local positive control on B");
        const isCipher = (id) => (frame) => frame[4]?.[0]?.Payload?.Id === id;
        const rejectCrossReplicaEvent = (frames) => assert.ok(!frames.some(isCipher(aCipher.id)), "unexpected A event delivered");
        const fromA = await onA.through(isCipher(aCipher.id));
        assert.throws(() => rejectCrossReplicaEvent(fromA), /unexpected A event delivered/);
        const fromB = await onB.through(isCipher(bCipher.id));
        // Keep listening through the N1 tail budget in case a future asynchronous transport delivers after B's marker.
        const deadline = performance.now() + 3_000;
        while (performance.now() < deadline) {
            try {
                fromB.push(await onB.next(deadline - performance.now()));
            } catch (e) {
                if (e.message !== "Timed out waiting until the hub sends a message") throw e;
                break;
            }
        }
        rejectCrossReplicaEvent(fromB);
        lab.event("notification-control", { originReceived: true, bLocalReceived: true, bReceivedFromA: false, tailMs: 3000 });
        await record("notifications", ledger, [acknowledged, acknowledged]);
    });

    await t.test("session termination, read-only PostgreSQL and process pause/resume", async () => {
        const ledger = lab.ledger("read-only");
        await lab.db.pause();
        try {
            const answers = await Promise.allSettled(["A", "B"].map((replica) =>
                lab.call(replica, "GET", "/api/sync", { ...auth, signal: AbortSignal.timeout(600) })));
            assert.ok(answers.every((answer) => answer.status === "rejected"), "paused database stalls both existing pools");
        } finally {
            await lab.db.resume();
        }
        const severed = Number(await lab.db.terminateSessions());
        assert.ok(severed >= 2);
        await lab.db.readOnly(true);
        try {
            await sync("B");
            const answer = await createCipher(ledger, "A");
            assert.equal(answer.outcome, "rejected", "fresh database sessions inherit the read-only setting");
        } finally {
            await lab.db.readOnly(false);
        }
        await lab.replicaFault("A", "pause");
        try {
            await assert.rejects(() => lab.call("A", "GET", "/api/config", { signal: AbortSignal.timeout(600) }),
                { name: "TimeoutError" });
            await sync("B");
        } finally {
            await lab.replicaFault("A", "resume");
        }
        await sync("A");
        expectStatus(await createCipher(ledger, "A"), 200, "write after reset of read-only mode");
        lab.event("primitives-observed", { severed, dbPaused: true, replicaPaused: true, readOnlyRejected: true });
        await record("read-only", ledger, [absent, acknowledged]);
    });

    await t.test("both processes schedule jobs, and admin config applies immediately only on A", async () => {
        // Accelerate the same scheduled job explicitly for the witness, while leaving both schedulers enabled.
        const schedule = { SEND_PURGE_SCHEDULE: "* * * * * *", JOB_POLL_INTERVAL_MS: "50" };
        await lab.replicaFault("A", "stop");
        await lab.replicaFault("A", "restart", schedule);
        await lab.replicaFault("B", "restart", schedule);
        await Promise.all(["A", "B"].map((replica) =>
            until(`${replica} runs Send purge`, () => lab.server(replica).log.includes("[DEBUG] Purging sends"), 8_000)));
        lab.event("job-control", { sendPurgeRan: ["A", "B"] });

        const ledger = lab.ledger("config-local");
        assert.deepEqual(await Promise.all(["A", "B"].map(signupDisabled)), [false, false]);
        expectStatus(await mutate(ledger, "A", { kind: "signup-policy", actor: "admin" }, "POST", "/admin/config",
            { json: { signups_allowed: false } }), 200, "save shared configuration from A");
        assert.deepEqual(await Promise.all(["A", "B"].map(signupDisabled)), [true, false]);
        ledger.seal();
        await verify("config-local-before-restart", ledger, [acknowledged], "A");
        await lab.replicaFault("A", "restart");
        await lab.replicaFault("B", "restart");
        assert.deepEqual(await Promise.all(["A", "B"].map(signupDisabled)), [true, true]);
        lab.event("config-control", { beforeRestart: [true, false], afterRestart: [true, true] });
        await verify("config-local-after-restart", ledger, [acknowledged]);
        for (const scenario of completed) await verify(`${scenario.name}-after-both-restart`, scenario.ledger, scenario.expected);
    });
});
