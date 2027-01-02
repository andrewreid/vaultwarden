import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { Hub, PASSWORD_HASH, Recorder, encrypted, until } from "../standalone-baseline/lib.mjs";
import { Lab } from "./lab.mjs";
import { ReconciliationFailure, UnverifiedLedger, reconcile } from "./ledger.mjs";

const acknowledged = "acknowledged-and-present";
const exec = promisify(execFile);
const absent = "rejected-and-absent";
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const fingerprint = (value) => sha256(JSON.stringify(value));
const presence = (exists) => exists ? "present" : "absent";
const sqlLiteral = (value) => "'" + value.replaceAll("'", "''") + "'";
const userWhere = (effect) => `email = ${sqlLiteral(effect.email)}`;
const deviceWhere = (effect) => `uuid = ${sqlLiteral(effect.device)}` +
    (effect.email ? ` AND user_uuid IN (SELECT uuid FROM users WHERE ${userWhere(effect)})` : "");

const stateQueries = {
    user: (effect) => `SELECT json_build_array(uuid, enabled, email, name, encode(password_hash, 'hex'),
        encode(salt, 'hex'), password_iterations, akey, private_key, public_key, client_kdf_type,
        client_kdf_iter, client_kdf_memory, client_kdf_parallelism) FROM users WHERE ${userWhere(effect)}`,
    device: (effect) => `SELECT json_build_array(uuid, user_uuid, name, atype, refresh_token)
        FROM devices WHERE ${deviceWhere(effect)}`,
    "push-device": (effect) => `SELECT json_build_array(push_uuid, push_token) FROM devices WHERE ${deviceWhere(effect)}`,
    "attachment-metadata": (effect, witness) => `SELECT json_build_array(id, file_name, akey, file_size)
        FROM attachments WHERE cipher_uuid = ${sqlLiteral(effect.cipher)} AND ${witness.id
        ? `id = ${sqlLiteral(witness.id)}`
        : `file_name = ${sqlLiteral(encrypted(effect.marker))}`}`,
};

const cipherFields = ({ name, notes, type, favorite, secureNote, deletedDate }) =>
    [name, notes, type, favorite, secureNote?.type, deletedDate ?? null];
const cipherSnapshot = ({ attachments: _attachments, ...body }) => fingerprint(body);

function expectStatus(answer, status, operation) {
    assert.equal(answer.status, status, operation);
    return answer.body;
}

// Registration's first POST only returns a token in this lab (SIGNUPS_VERIFY=false).
// The account and device writes use the same ledger as the scenario mutations.
class Enrollment extends Recorder {
    constructor(lab, replica, ledger) {
        super(lab.server(replica));
        Object.assign(this, { lab, replica, ledger });
    }

    call(actor, method, path, options) {
        let effect;
        let witness;
        if (path === "/identity/accounts/register/finish") {
            effect = { kind: "user", email: options.json.email, actor };
            witness = async () => {
                const row = await this.lab.db.sql(stateQueries.user(effect));
                const [, , , , passwordHash, salt, , key, privateKey, publicKey] = JSON.parse(row);
                assert.ok(passwordHash && salt && key === options.json.masterPasswordUnlock.masterKeyWrappedUserKey &&
                    privateKey === options.json.userAsymmetricKeys.encryptedPrivateKey &&
                    publicKey === options.json.userAsymmetricKeys.publicKey, "registration stored the fixture credentials and keys");
                return { digest: sha256(row) };
            };
        } else if (path === "/identity/connect/token") {
            effect = { kind: "device", device: options.form.deviceIdentifier, email: options.form.username, actor };
            witness = async () => {
                const row = await this.lab.db.sql(stateQueries.device(effect));
                const [, , name, type, refreshToken] = JSON.parse(row);
                assert.ok(name === options.form.deviceName && type === Number(options.form.deviceType) && refreshToken,
                    "login stored the fixture device");
                return { digest: sha256(row) };
            };
        } else {
            assert.equal(path, "/identity/accounts/register/send-verification-email");
        }
        return this.lab.call(this.replica, method, path, options, { ledger: this.ledger, effect, witness });
    }
}

test("two-replica fault environment", { timeout: 420_000 }, async (t) => {
    const lab = new Lab();
    let interrupted = false;
    let cleanedUp = false;
    // Node can detect unhandled async errors after the test body and its cleanup have finished.
    process.once("exit", (code) => {
        if (!cleanedUp || (code !== 0 && !interrupted)) process.stderr.write(`Fault evidence retained at ${lab.evidence}\n`);
        else if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    });
    const interrupt = (code) => {
        if (interrupted) return;
        interrupted = true;
        void lab.close().then(() => {
            cleanedUp = true;
            process.exit(code);
        }, (e) => {
            process.stderr.write(`${e.message}\n`);
            process.exit(1);
        });
    };
    const onTerm = () => interrupt(143);
    const onInt = () => interrupt(130);
    const onHup = () => interrupt(129);
    process.on("SIGTERM", onTerm);
    process.on("SIGINT", onInt);
    process.on("SIGHUP", onHup);
    t.after(async () => {
        await lab.close();
        cleanedUp = true;
        process.off("SIGTERM", onTerm);
        process.off("SIGINT", onInt);
        process.off("SIGHUP", onHup);
    });
    if (lab.keepEvidence) t.diagnostic(`Evidence in ${lab.evidence}`);
    try {
        await lab.start();
    } catch (error) {
        if (!interrupted) throw error;
    }
    if (interrupted) return;

    const drill = t.test.bind(t);
    const pushSkip = !lab.pushEnabled && "requires process-local TLS root trust on Linux";
    if (pushSkip) t.diagnostic(`Skipping push enrollment, push-token witness and relay failure: ${pushSkip}`);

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
        return lab.call(replica, method, path, { ...auth, ...options }, { ledger, effect: { actor, ...effect }, witness });
    }

    async function registerPush(ledger) {
        const pushToken = "fixture-device-token";
        const effect = { kind: "push-device", device: mobile.id, email: editor.account.email, tokenDigest: sha256(pushToken) };
        const answer = await mutate(ledger, "B", effect, "PUT", `/api/devices/identifier/${mobile.id}/token`,
            { token: mobile.token, json: { pushToken } }, async () => {
                const row = await lab.db.sql(stateQueries["push-device"](effect));
                const [id, token] = JSON.parse(row);
                assert.ok(id && token === pushToken, "push registration stored the exact token and a relay ID");
                return { digest: sha256(row) };
            });
        expectStatus(answer, 200, "device push registration");
        assert.ok(lab.push.submissions.some(({ path, mode }) => path === "/identity/connect/token" && mode === "ok"));
        assert.ok(lab.push.submissions.some(({ path, mode }) => path === "/relay/push/register" && mode === "ok"));
    }

    function cipherSql(id) {
        return `SELECT json_build_array(name, notes, atype, data, fields, password_history, deleted_at, updated_at)
            FROM ciphers WHERE uuid = ${sqlLiteral(id)}`;
    }

    function writeCipher(ledger, replica, { marker = randomUUID(), id, notes = null, favorite = false, expectedRejection } = {}) {
        const json = { type: 2, name: encrypted(marker), notes, favorite, secureNote: { type: 0 } };
        const effect = { kind: "cipher", marker, id, object: `cipher:${marker}`, content: fingerprint(cipherFields(json)),
            expectedRejection };
        return mutate(ledger, replica, effect, id ? "PUT" : "POST", id ? `/api/ciphers/${id}` : "/api/ciphers", { json },
            async (body) => {
                assert.equal(fingerprint(cipherFields(body)), effect.content, "response contains the requested cipher");
                const row = await lab.db.sql(cipherSql(body.id));
                assert.ok(row, "acknowledged cipher has a SQL row");
                return { id: body.id, digest: cipherSnapshot(body), storedDigest: sha256(row) };
            });
    }

    function unavailable(answer) {
        assert.equal(answer.status, 503);
        assert.deepEqual(answer.body, { error: "temporarily_unavailable" });
        assert.equal(answer.headers["retry-after"], "5");
        assert.match(answer.headers["cache-control"], /no-store/);
        assert.equal(answer.outcome, "ambiguous-no-response");
    }
    const revision = () => lab.db.sql(`SELECT updated_at FROM users WHERE email = ${sqlLiteral(editor.account.email)}`);
    async function rolledBack(markers, before) {
        for (const marker of markers) assert.equal(await lab.db.sql(
            `SELECT count(*) FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}`), "0");
        assert.equal(await revision(), before, "the aborted mutation did not advance the revision");
        await until("replica sessions leave no transaction or lock behind", async () => await lab.db.sql(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B') AND xact_start IS NOT NULL") === "0");
        lab.event("rollback-observed", { rowsAbsent: true, revisionUnchanged: true, transactionsRemaining: 0 });
    }
    async function retryCipher(ledger, replica, marker, favorite = false) {
        expectStatus(await writeCipher(ledger, replica, { marker, favorite }), 200, "same request after recovery");
        assert.equal(await lab.db.sql(`SELECT count(*) FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}`), "1");
        if (favorite) assert.equal(await lab.db.sql(`SELECT count(*) FROM favorites
            INNER JOIN ciphers ON ciphers.uuid = favorites.cipher_uuid WHERE ciphers.name = ${sqlLiteral(encrypted(marker))}`), "1");
    }

    // A separate session that blocks writes to a table until release() ends it, and in ACCESS EXCLUSIVE mode also reads.
    // `ended` is true if the session was cut off.
    async function lockTable(table, mode = "SHARE") {
        const ended = lab.db.sql(`BEGIN; LOCK TABLE ${table} IN ${mode} MODE; SELECT pg_sleep(40); COMMIT;`,
            { application: "fault-lock", timeout: 45_000 }).then(() => false, () => true);
        let pid;
        await until("the table lock is held", async () => pid = await lab.db.sql(
            "SELECT pid FROM pg_stat_activity WHERE application_name = 'fault-lock' AND wait_event = 'PgSleep'"));
        const release = async () => {
            await lab.db.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'fault-lock'");
            await ended;
        };
        return { pid: Number(pid), ended, release };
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
                const id = witness.id ?? effect.id;
                const row = id && await lab.db.sql(cipherSql(id));
                if (effect.deleted || (id && !row)) return presence(Boolean(row));
                const ciphers = (await sync(replica)).ciphers.filter((cipher) => id ? cipher.id === id : cipher.name === encrypted(effect.marker));
                if (id && !ciphers.length) return "partial";
                if (!ciphers.length) return "absent";
                if (ciphers.length !== 1) return "partial";
                const intact = witness.digest
                    ? cipherSnapshot(ciphers[0]) === witness.digest && sha256(row) === witness.storedDigest
                    : fingerprint(cipherFields(ciphers[0])) === effect.content;
                return intact ? "present" : "partial";
            }
            case "user":
            case "device":
            case "push-device":
            case "attachment-metadata": {
                const row = await lab.db.sql(stateQueries[effect.kind](effect, witness));
                if (!row) return "absent";
                if (row.includes("\n")) return "partial";
                if (witness.digest) {
                    const digest = effect.kind === "attachment-metadata" ? fingerprint(JSON.parse(row)) : sha256(row);
                    return digest === witness.digest ? "present" : "partial";
                }
                if (effect.kind === "push-device") {
                    const [id, token] = JSON.parse(row);
                    if (!id && !token) return "absent";
                    return id && token && sha256(token) === effect.tokenDigest ? "present" : "partial";
                }
                if (effect.kind === "attachment-metadata") {
                    return fingerprint(JSON.parse(row).slice(1)) === effect.content ? "present" : "partial";
                }
                return "present";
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
        lab.seal(ledger);
        await verify(name, ledger, expected);
        completed.push({ name, ledger, expected });
    }

    async function rejectedEvidence(name, ledger, classification) {
        await assert.rejects(() => reconcile(ledger.path, probe), (error) => {
            assert.ok(error instanceof ReconciliationFailure, name);
            assert.ok(error.report.results.some((result) => result.classification === classification), name);
            lab.event("negative-control-detected", { name, ...error.report });
            return true;
        });
    }

    async function corrupt(name, ledger, apply, restore, classification = "partial-effect") {
        await apply();
        try {
            await rejectedEvidence(name, ledger, classification);
        } finally {
            await restore();
        }
    }

    if (lab.pushEnabled) await registerPush(enrollment);
    await record("enrollment", enrollment, Array(lab.pushEnabled ? 4 : 3).fill(acknowledged));

    await drill("write via A, read via B, detect deleted acknowledgement and ledger gaps", async () => {
        for (const replica of ["A", "B"]) {
            const { stdout } = await exec(process.execPath, ["--test", "--test-reporter=tap", "--test-name-pattern=^server information$",
                join(import.meta.dirname, "../standalone-baseline/api.test.mjs")], {
                env: { ...process.env, VW_BASELINE_URL: lab.server(replica).url, VW_BASELINE_DOMAIN: lab.server("A").url },
                timeout: 20_000,
            });
            assert.match(stdout, /^# tests 1$/m);
            assert.match(stdout, /^# pass 1$/m);
            assert.match(stdout, /^ok 1 - server information$/m, "the selected fixture itself passed");
        }
        lab.event("baseline-fixture", { name: "server information", replicas: ["A", "B"] });

        const ledger = lab.ledger("cross-replica");
        const { id, revisionDate } = expectStatus(await writeCipher(ledger, "A"), 200, "create cipher on A");
        const found = expectStatus(await lab.call("B", "GET", `/api/ciphers/${id}`, auth), 200, "read cipher on B");
        assert.equal(found.revisionDate, revisionDate);
        await record("cross-replica", ledger, [acknowledged]);
        const untracked = randomUUID();
        await assert.rejects(() => lab.call("A", "POST", "/api/ciphers", {
            ...auth, json: { type: 2, name: encrypted(untracked), secureNote: { type: 0 } },
        }), /Mutation requires a lab ledger/);
        assert.ok(!(await sync("B")).ciphers.some(({ name }) => name === encrypted(untracked)));
        const empty = lab.ledger("deliberate-empty");
        lab.seal(empty);
        await assert.rejects(() => reconcile(empty.path, probe), UnverifiedLedger);
        lab.event("deliberate-untracked-write-blocked");

        const loss = lab.ledger("deliberate-loss");
        const lost = expectStatus(await writeCipher(loss, "A"), 200, "create deliberate loss control");
        lab.seal(loss);
        assert.equal(await lab.db.sql(`DELETE FROM ciphers WHERE uuid = ${sqlLiteral(lost.id)} RETURNING uuid`), lost.id);
        await rejectedEvidence("acknowledged-cipher-removed", loss, "acknowledged-and-LOST");

        const good = readFileSync(ledger.path, "utf8").trimEnd().split("\n");
        for (const missing of ["attempt", "response", "sealed"]) {
            const path = join(lab.evidence, `deliberate-gap-${missing}.ndjson`);
            writeFileSync(path, good.filter((line) => JSON.parse(line).event !== missing).join("\n") + "\n", { mode: 0o600 });
            await assert.rejects(() => reconcile(path, probe), UnverifiedLedger);
            lab.event("deliberate-gap-detected", { missing });
        }
    });

    await drill("content witnesses reject cipher, account and device corruption", async () => {
        const ledger = lab.ledger("content-integrity");
        const { id } = expectStatus(await writeCipher(ledger, "A"), 200, "create cipher for corruption controls");
        await record("content-integrity", ledger, [acknowledged]);
        const where = `WHERE uuid = ${sqlLiteral(id)}`;
        const data = await lab.db.sql(`SELECT data FROM ciphers ${where}`);
        const edits = [
            ["cipher-data", "data = '{}'", `data = ${sqlLiteral(data)}`],
            ["cipher-notes", "notes = 'corrupted'", "notes = NULL"],
            ["cipher-trash", "deleted_at = CURRENT_TIMESTAMP", "deleted_at = NULL"],
        ];
        for (const [name, changed, restore] of edits) {
            await corrupt(name, ledger, () => lab.db.sql(`UPDATE ciphers SET ${changed} ${where}`),
                () => lab.db.sql(`UPDATE ciphers SET ${restore} ${where}`));
        }
        const account = `WHERE ${userWhere({ email: editor.account.email })}`;
        const originalHash = await lab.db.sql(`SELECT encode(password_hash, 'hex') FROM users ${account}`);
        for (const [name, changed, restore] of [
            ["account-password", "password_hash = ''::bytea", `password_hash = decode(${sqlLiteral(originalHash)}, 'hex')`],
            ["account-key", "akey = ''", `akey = ${sqlLiteral(encrypted("user key"))}`],
        ]) {
            await corrupt(name, enrollment, () => lab.db.sql(`UPDATE users SET ${changed} ${account}`),
                () => lab.db.sql(`UPDATE users SET ${restore} ${account}`));
        }
        const editorWhere = `WHERE uuid = ${sqlLiteral(editor.id)}`;
        await corrupt("device-name", enrollment, () => lab.db.sql(`UPDATE devices SET name = '' ${editorWhere}`),
            () => lab.db.sql(`UPDATE devices SET name = ${sqlLiteral(editor.name)} ${editorWhere}`));
        if (lab.pushEnabled) {
            const mobileWhere = `WHERE uuid = ${sqlLiteral(mobile.id)}`;
            const originalToken = await lab.db.sql(`SELECT push_token FROM devices ${mobileWhere}`);
            await corrupt("device-push-token", enrollment, () => lab.db.sql(`UPDATE devices SET push_token = 'wrong-token' ${mobileWhere}`),
                () => lab.db.sql(`UPDATE devices SET push_token = ${sqlLiteral(originalToken)} ${mobileWhere}`));
        }
    });

    await drill("ordered updates and deletes survive reconciliation", async () => {
        const updated = lab.ledger("updated-cipher");
        const marker = randomUUID();
        const { id } = expectStatus(await writeCipher(updated, "A", { marker }), 200, "create before update");
        const where = `WHERE uuid = ${sqlLiteral(id)}`;
        const before = await lab.db.sql(`SELECT updated_at FROM ciphers ${where}`);
        const notes = encrypted("updated notes");
        expectStatus(await writeCipher(updated, "B", { marker, id, notes }), 200, "update on B");
        const after = await lab.db.sql(`SELECT updated_at FROM ciphers ${where}`);
        await record("updated-cipher", updated, ["acknowledged-superseded", acknowledged]);
        await corrupt("acknowledged-update-reverted", updated,
            () => lab.db.sql(`UPDATE ciphers SET notes = NULL, updated_at = ${sqlLiteral(before)} ${where}`),
            () => lab.db.sql(`UPDATE ciphers SET notes = ${sqlLiteral(notes)}, updated_at = ${sqlLiteral(after)} ${where}`));

        const deleted = lab.ledger("deleted-cipher");
        const other = randomUUID();
        const removed = expectStatus(await writeCipher(deleted, "B", { marker: other }), 200, "create before delete").id;
        const saved = await lab.db.sql(`SELECT row_to_json(ciphers) FROM ciphers WHERE uuid = ${sqlLiteral(removed)}`);
        const effect = { kind: "cipher", id: removed, object: `cipher:${other}`, deleted: true };
        expectStatus(await mutate(deleted, "A", effect, "DELETE", `/api/ciphers/${removed}`), 200, "delete on A");
        await record("deleted-cipher", deleted, ["acknowledged-superseded", "acknowledged-delete-absent"]);
        await corrupt("acknowledged-delete-reappeared", deleted,
            () => lab.db.sql(`INSERT INTO ciphers SELECT * FROM json_populate_record(NULL::ciphers, ${sqlLiteral(saved)})`),
            () => lab.db.sql(`DELETE FROM ciphers WHERE uuid = ${sqlLiteral(removed)}`), "acknowledged-and-LOST");
    });

    await drill("kill A between the commit of a mutation and its answer, then restart A", async () => {
        const ledger = lab.ledger("kill-a");
        expectStatus(await writeCipher(ledger, "A"), 200, "pre-fault write on A");
        const marker = randomUUID();
        // The answer lists the attachments of the new cipher, which are only read after the commit.
        const blocker = await lockTable("attachments", "ACCESS EXCLUSIVE");
        const pending = writeCipher(ledger, "A", { marker });
        try {
            await until("A has committed and waits to read its answer", async () => await lab.db.sql(
                `SELECT (SELECT count(*) FROM ciphers WHERE name = ${sqlLiteral(encrypted(marker))}), (SELECT count(*)
                FROM pg_stat_activity WHERE application_name = 'vw-A' AND wait_event_type = 'Lock')`) === "1|1", 5_000);
            await lab.replicaFault("A", "kill");
            await assert.rejects(() => lab.replicaFault("A", "kill"), /already down/);
            assert.equal((await pending).outcome, "ambiguous-no-response");
        } finally {
            await blocker.release();
            await pending;
        }
        expectStatus(await writeCipher(ledger, "B"), 200, "write on surviving B");
        await lab.replicaFault("A", "restart");
        expectStatus(await writeCipher(ledger, "A"), 200, "write on restarted A");
        await record("kill-a", ledger, [acknowledged, "ambiguous-present", acknowledged, acknowledged]);
        await verify("kill-a-through-restarted-A", ledger, [acknowledged, "ambiguous-present", acknowledged, acknowledged], "A");
    });

    await drill("PostgreSQL SIGKILL preserves default durable acknowledgements", async () => {
        const ledger = lab.ledger("postgres-crash");
        const before = await lab.db.sql("SELECT pg_postmaster_start_time()");
        assert.equal(await lab.db.sql("SHOW synchronous_commit"), "on");
        for (const replica of ["A", "B"]) expectStatus(await writeCipher(ledger, replica), 200, "pre-crash write");
        await lab.db.crash();
        await lab.db.restart();
        assert.notEqual(await lab.db.sql("SELECT pg_postmaster_start_time()"), before);
        await record("postgres-crash", ledger, [acknowledged, acknowledged]);
    });

    // Blocks one write through each replica, then restarts PostgreSQL so that neither can commit. `reached` is called
    // at the points where another drill makes this fail.
    async function restartWithBlockedWrites(ledger, reached = () => {}) {
        for (const replica of ["A", "B"]) expectStatus(await writeCipher(ledger, replica), 200, "before database restart");
        const before = await revision();
        const markers = [randomUUID(), randomUUID()];
        const blocker = await lockTable("ciphers");
        const pending = ["A", "B"].map((replica, index) => writeCipher(ledger, replica, { marker: markers[index] }));
        try {
            let blocked;
            await until("both replica writes wait for the table lock", async () => {
                const rows = await lab.db.sql(`SELECT application_name, pid FROM pg_stat_activity
                    WHERE application_name IN ('vw-A','vw-B') AND wait_event_type = 'Lock' ORDER BY 1`);
                blocked = rows.split("\n").map((row) => row.split("|"));
                return blocked.map(([application]) => application).join() === "vw-A,vw-B";
            });
            // The shutdown ends all sessions at once. If the lock holder ended first, a blocked insert could commit before
            // its own session ended. The stopped holder keeps the lock until both blocked sessions have exited.
            await lab.db.holdBackend(blocker.pid);
            reached("holder-stopped");
            lab.event("postgres-stop", { blockedReplicas: ["A", "B"] });
            await lab.db.beginStop();
            reached("shutdown-begun");
            await lab.db.backendsExited(blocked.map(([, pid]) => Number(pid)));
            const interrupted = await Promise.all(pending);
            // A read deadline would leave the reply unknown. Both replicas must have answered with an error.
            for (const answer of interrupted) unavailable(answer);
            await lab.db.releaseBackend();
            await lab.db.stop();
            assert.equal(await blocker.ended, true, "the lock holder lost its connection");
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
            await rolledBack(markers, before);
            for (const [index, replica] of ["A", "B"].entries()) await retryCipher(ledger, replica, markers[index]);
            await record("postgres-restart", ledger, [acknowledged, acknowledged,
                "ambiguous-superseded", "ambiguous-superseded", acknowledged, acknowledged]);
        } finally {
            // Whatever failed, the later drills need a running PostgreSQL and a free table.
            await lab.db.recover();
            await blocker.release();
            await Promise.allSettled(pending);
        }
    }

    await drill("restart PostgreSQL while both pools have blocked mutations",
        () => restartWithBlockedWrites(lab.ledger("postgres-restart")));

    await drill("a restart drill that fails part way leaves the table free and PostgreSQL running", async () => {
        for (const point of ["holder-stopped", "shutdown-begun"]) {
            const injected = new Error(`injected failure at ${point}`);
            await assert.rejects(() => restartWithBlockedWrites(lab.ledger(`failed-restart-${point}`), (reached) => {
                if (reached === point) throw injected;
            }), (error) => error === injected);
            const ledger = lab.ledger(`after-failed-restart-${point}`);
            for (const replica of ["A", "B"]) expectStatus(await writeCipher(ledger, replica), 200, `write after ${point}`);
            await record(`after-failed-restart-${point}`, ledger, [acknowledged, acknowledged]);
        }
    });

    await drill("a write interrupted after its cipher insert rolls back its data and revision", async () => {
        const ledger = lab.ledger("refused-before-commit");
        // Favoriting writes a child row after inserting the cipher, inside the same transaction.
        const before = await revision();
        const marker = randomUUID();
        const blocker = await lockTable("favorites");
        const pending = writeCipher(ledger, "A", { marker, favorite: true });
        try {
            await until("A waits for the favorite write after its insert", async () => await lab.db.sql(
                "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'vw-A' AND wait_event_type = 'Lock'") === "1");
            assert.equal(await lab.db.sql(`SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
                WHERE application_name = 'vw-A' AND wait_event_type = 'Lock'`), "1");
            unavailable(await pending);
        } finally {
            await blocker.release();
            await Promise.allSettled([pending]);
        }
        await rolledBack([marker], before);
        await retryCipher(ledger, "A", marker, true);
        await record("refused-before-commit", ledger, ["ambiguous-superseded", acknowledged]);
    });

    await drill("mail rejection, push failure and a file write fault leave distinguishable effects", async () => {
        const ledger = lab.ledger("service-faults");
        const invite = (name) => {
            const { email } = a.account(name);
            const effect = { kind: "user", email, actor: "admin" };
            return mutate(ledger, "A", effect, "POST", "/admin/invite", { json: { email } }, async () => {
                const row = await lab.db.sql(stateQueries.user(effect));
                assert.ok(row, "acknowledged invite has a SQL row");
                return { digest: sha256(row) };
            });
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

        if (lab.pushEnabled) lab.serviceFault("push", "fail");
        let cipher;
        try {
            cipher = expectStatus(await writeCipher(ledger, "A"), 200, "cipher create");
            // The write doesn't wait for the relay
            if (lab.pushEnabled) await until("the relay rejects the push", () =>
                lab.push.submissions.some(({ item, mode }) => item === cipher.id && mode === "fail"), 5_000);
        } finally {
            if (lab.pushEnabled) lab.serviceFault("push", "ok");
        }

        async function reserve(content) {
            const marker = randomUUID();
            const json = { key: encrypted("attachment key"), fileName: encrypted(marker), fileSize: content.length };
            const effect = { kind: "attachment-metadata", cipher: cipher.id, marker,
                content: fingerprint([json.fileName, json.key, json.fileSize]) };
            const result = await mutate(ledger, "A", effect, "POST", `/api/ciphers/${cipher.id}/attachment/v2`, {
                json,
            }, ({ attachmentId, cipherResponse }) => {
                const metadata = cipherResponse.attachments.find(({ id }) => id === attachmentId);
                const row = [attachmentId, metadata.fileName, metadata.key, Number(metadata.size)];
                assert.equal(fingerprint(row.slice(1)), effect.content, "reservation acknowledges exact metadata");
                return { id: attachmentId, digest: fingerprint(row) };
            });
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
        lab.event("service-effects", { smtpAccepted: 1, smtpRejected: 1, pushRejected: lab.pushEnabled ? 1 : undefined,
            attachmentMetadataRetained: true, uploadFailureStatus: failure.status, storage: lab.s3 ? "s3" : "local" });
        await record("service-faults", ledger, [acknowledged, absent, acknowledged, acknowledged, absent, acknowledged, acknowledged]);
        const where = `WHERE id = ${sqlLiteral(stored.attachment)} AND cipher_uuid = ${sqlLiteral(stored.cipher)}`;
        for (const [name, patch, restore] of [
            ["attachment-key", "akey = ''", `akey = ${sqlLiteral(encrypted("attachment key"))}`],
            ["attachment-size", "file_size = file_size + 1", "file_size = file_size - 1"],
        ]) {
            await corrupt(name, ledger, () => lab.db.sql(`UPDATE attachments SET ${patch} ${where}`),
                () => lab.db.sql(`UPDATE attachments SET ${restore} ${where}`));
        }
        const file = `${stored.cipher}/${stored.attachment}`;
        const writeBytes = (bytes) => lab.s3
            ? lab.s3.objects.set(`attachments/${file}`, Buffer.from(bytes))
            : writeFileSync(join(lab.attachments, file), bytes);
        await corrupt("attachment-bytes", ledger, () => writeBytes("corrupted"), () => writeBytes(content));
    });

    await drill("without a shared bus, a live B socket misses A's event", async (t) => {
        const ledger = lab.ledger("notifications");
        const hub = (replica, token) => Hub.connect(t, `${lab.server(replica).url}/notifications/hub?access_token=${token}`);
        const [onA, onB] = await Promise.all([hub("A", editor.token), hub("B", mobile.token)]);
        const aCipher = expectStatus(await writeCipher(ledger, "A"), 200, "notification origin");
        const bCipher = expectStatus(await writeCipher(ledger, "B"), 200, "local positive control on B");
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

    await drill("session termination, read-only PostgreSQL and process pause/resume", async () => {
        const ledger = lab.ledger("read-only");
        await lab.db.sql("CREATE TABLE freeze_witness (id integer PRIMARY KEY)");
        assert.equal(await lab.db.answersNewConnection(), true);
        const writer = lab.db.sql("INSERT INTO freeze_witness SELECT 1 FROM pg_sleep(4) RETURNING id",
            { application: "freeze-writer", timeout: 16_000 });
        // Attach a rejection handler before probing the session. Keep its actual result for the recovery check.
        const outcome = writer.then((value) => ({ value }), (error) => ({ error }));
        await until("the write has reached PostgreSQL and is waiting in pg_sleep", async () =>
            await lab.db.sql("SELECT count(*) FROM pg_stat_activity WHERE application_name = 'freeze-writer' AND wait_event = 'PgSleep'") === "1");
        await lab.db.pause();
        try {
            const [answers, observer, completion] = await Promise.all([
                Promise.allSettled(["A", "B"].map((replica) =>
                    lab.call(replica, "GET", "/api/sync", { ...auth, signal: AbortSignal.timeout(600) }))),
                lab.db.answersNewConnection(),
                Promise.race([outcome, delay(5_000, "paused")]),
            ]);
            assert.ok(answers.every((answer) => answer.status === "rejected"), "paused database stalls both existing pools");
            assert.equal(observer, false, "new observer receives no PostgreSQL response during the freeze");
            assert.equal(completion, "paused", "the in-flight write must stay pending beyond its unpaused delay");
        } finally {
            await lab.db.resume();
        }
        assert.equal(await writer, "1");
        assert.equal(await lab.db.sql("SELECT id FROM freeze_witness"), "1");
        assert.equal(await lab.db.answersNewConnection(), true);
        lab.event("postgres-freeze-observed", { writerPendingDuringPause: true, observerAnsweredDuringPause: false,
            writerCommittedAfterResume: true });
        const severed = Number(await lab.db.terminateSessions());
        assert.ok(severed >= 2);
        await lab.db.readOnly(true);
        const before = await revision();
        const marker = randomUUID();
        try {
            await sync("B");
            const answer = await writeCipher(ledger, "A", { marker });
            unavailable(answer);
        } finally {
            await lab.db.readOnly(false);
        }
        await rolledBack([marker], before);
        await lab.replicaFault("A", "pause");
        try {
            await assert.rejects(() => lab.call("A", "GET", "/api/config", { signal: AbortSignal.timeout(600) }),
                { name: "TimeoutError" });
            await sync("B");
        } finally {
            await lab.replicaFault("A", "resume");
        }
        await sync("A");
        await retryCipher(ledger, "A", marker);
        lab.event("primitives-observed", { severed, dbPaused: true, replicaPaused: true, readOnlyRejected: true });
        await record("read-only", ledger, ["ambiguous-superseded", acknowledged]);
    });

    await drill("both processes schedule jobs, and admin config applies immediately only on A", async () => {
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
        lab.seal(ledger);
        await verify("config-local-before-restart", ledger, [acknowledged], "A");
        await rejectedEvidence("config-stale-on-B", ledger, "acknowledged-and-LOST");
        for (const replica of ["A", "B"]) {
            const previousPid = lab.server(replica).pid;
            await lab.replicaFault(replica, "restart");
            assert.notEqual(lab.server(replica).pid, previousPid, `${replica} has a new process`);
        }
        assert.deepEqual(await Promise.all(["A", "B"].map(signupDisabled)), [true, true]);
        lab.event("config-control", { beforeRestart: [true, false], afterRestart: [true, true] });
        await verify("config-local-after-restart", ledger, [acknowledged]);
        for (const scenario of completed) await verify(`${scenario.name}-after-both-restart`, scenario.ledger, scenario.expected);
    });
});
