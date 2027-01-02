// FIL-03: uploads and deletions that are interrupted on one of two managed replicas, and what the other makes of it.
// See docs/ha/FIL-03-upload-delete-recovery.md. Run with `tools/fault-environment/run.sh file-recovery`.
//
// Each replica has a proxy of its own to the database, which interrupts it at a chosen statement. The S3 stub does the same
// for a request to the storage. The numbers in the names are those of the drills in the document.
import assert from "node:assert/strict";
import { createHash, generateKeyPairSync } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { PASSWORD_HASH, Recorder, Server, encrypted, signUp, until } from "../standalone-baseline/lib.mjs";
import { PostgresProxy } from "../standalone-baseline/pg-proxy.mjs";
import { startupDrills } from "./file-recovery-startup.mjs";
import { Lab } from "./lab.mjs";
import { s3Stub } from "./stubs.mjs";

const S3 = process.env.VW_FAULT_STORAGE === "s3";
const DEPLOYMENT = "file-recovery";
const KEY = encrypted("file key");
const FILE_NAME = encrypted("file name");
const SMALL = 1024;
const MIB = 1024 * 1024;
const TOO_LARGE = 2 * MIB;
// OpenDAL sends more than 5 MiB in parts
const MULTIPART = 6 * MIB;
// Takes long enough to write to be stopped halfway
const LARGE = 24 * MIB;
const LIMIT_KB = 300 * 1024;
const fill = (letter, size = SMALL) => Buffer.alloc(size, letter);
const sha256 = (bytes) => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;

function ok(answer, status = 200) {
    assert.equal(answer.status, status, JSON.stringify(answer.body));
    return answer.body;
}

test("interrupted uploads and deletions on two managed replicas", { timeout: 300_000, concurrency: 2 }, async (t) => {
    const lab = new Lab();
    const root = mkdtempSync(join(tmpdir(), "vw-fil03-"));
    const services = [];
    let cleanedUp;
    const cleanup = () => cleanedUp ??= (async () => {
        const results = [];
        // The servers first, as they use the others
        for (const service of services.reverse()) results.push(...await Promise.allSettled([service()]));
        results.push(...await Promise.allSettled([lab.close()]));
        rmSync(root, { recursive: true, force: true });
        if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        const errors = results.filter(({ status }) => status === "rejected").map(({ reason }) => reason);
        if (errors.length) throw new AggregateError(errors, "The cleanup failed");
    })();
    for (const [signal, code] of [["SIGTERM", 143], ["SIGINT", 130]]) {
        process.once(signal, () => void cleanup().finally(() => process.exit(code)));
    }
    t.after(cleanup);

    await lab.db.start();
    await lab.db.sql("CREATE DATABASE recovery");
    const sql = (statement) => lab.db.sql(statement, { database: "recovery" });
    await sql(`COMMENT ON DATABASE recovery IS 'vaultwarden deployment ${DEPLOYMENT}'`);
    const store = S3 ? await s3Stub() : undefined;
    if (store) services.push(() => store.close());

    const key = generateKeyPairSync("rsa", { modulusLength: 2048 }).privateKey.export({ type: "pkcs8", format: "pem" });
    writeFileSync(join(root, "key.pem"), key, { mode: 0o600 });
    const release = JSON.stringify({
        $release: {
            format: 1, deployment: DEPLOYMENT, profile: "standalone",
            providers: { config: "json", bus: "local", jobs: "local", availability: "standalone" },
            contracts: { config: 1, database: 1, bus: 1, jobs: 1, auth_state: 1, availability: 1 },
            signing_key: sha256(key),
        },
        domain: "http://localhost", rsa_key_filename: join(root, "key"),
        attachments_folder: store?.folder("attachments") ?? join(root, "attachments"),
        sends_folder: store?.folder("sends") ?? join(root, "sends"),
        icon_cache_folder: join(root, "icons"), templates_folder: join(root, "templates"),
        web_vault_enabled: false, disable_admin_token: true, job_poll_interval_ms: 0,
        user_attachment_limit: LIMIT_KB, user_send_limit: LIMIT_KB, org_events_enabled: true,
        login_ratelimit_max_burst: 1000, unauthenticated_ratelimit_max_burst: 1000, log_level: "info",
    });
    // The settings of a managed server with this release, at `name` in the root
    function managed(site, name, content, databaseUrl) {
        writeFileSync(join(root, name), content, { mode: 0o600 });
        return {
            // What lib.mjs sets for a standalone server is policy here
            WEB_VAULT_ENABLED: undefined, DISABLE_ADMIN_TOKEN: undefined, LOGIN_RATELIMIT_MAX_BURST: undefined,
            UNAUTHENTICATED_RATELIMIT_MAX_BURST: undefined, LOG_LEVEL: undefined, DOMAIN: undefined,
            VW_HA_CONFIG_MODE: "managed", VW_HA_DEPLOYMENT_ID: DEPLOYMENT, VW_HA_SITE_ID: site.toLowerCase(),
            VW_HA_POLICY_REVISION: sha256(content), CONFIG_FILE: join(root, name),
            DATABASE_URL: databaseUrl, DATABASE_TIMEOUT: "5", DATABASE_MAX_CONNS: "4",
        };
    }

    const replicas = {};
    for (const site of ["A", "B"]) {
        const proxy = await PostgresProxy.start(lab.db.url(site, "recovery"));
        services.push(() => proxy.stop());
        const settings = managed(site, "release.json", release, proxy.url);
        // The second one starts on the storage that the first has checked
        const server = await Server.start(settings);
        services.push(() => server.stop());
        replicas[site] = { proxy, server, restart: () => server.restart(settings),
            kill: () => server.terminate("SIGKILL").then(() => server.restart(settings)) };
    }
    const { A, B } = replicas;

    // Tokens are valid on both, so an account can use either
    async function account(name) {
        const a = await signUp(new Recorder(A.server), name);
        const b = new Recorder(B.server).device(a.account, "second");
        b.token = a.token;
        return { A: a, B: b };
    }
    let accounts = 0;
    const newAccount = () => account(`recovery-${++accounts}`);
    const user = await newAccount();

    const object = (target) => store ? store.objects.get(target.key)
        : existsSync(join(root, target.key)) ? readFileSync(join(root, target.key)) : undefined;
    async function state(target) {
        const size = await sql(target.kind === "attachment"
            ? `SELECT file_size FROM attachments WHERE id = '${target.file}' AND cipher_uuid = '${target.parent}'`
            : `SELECT data::json->>'size' FROM sends WHERE uuid = '${target.parent}'`);
        const bytes = object(target);
        if (!size) return bytes ? "Unreferenced" : "Gone";
        if (!bytes) return "Reserved";
        return bytes.length === Number(size) ? "Valid" : "Mismatch";
    }
    const row = ({ kind, parent, file }) => sql(kind === "attachment"
        ? `SELECT a::text FROM attachments a WHERE id = '${file}'` : `SELECT s::text FROM sends s WHERE uuid = '${parent}'`);
    const folderOf = (target) => dirname(join(root, target.key));
    // Files that are staged, or multipart uploads that are open
    const staged = () => store ? [...store.uploads.values()].map(({ key }) => key) : ["attachments", "sends"].flatMap((folder) => {
        const path = join(root, folder, ".incomplete");
        return existsSync(path) ? readdirSync(path).map((name) => join(path, name)) : [];
    });
    const deletesOf = (target) => store?.submissions.filter(({ operation, key }) => operation === "DELETE" && key.startsWith(target.key)) ?? [];
    // Of this account only, as the drills of the startup check run at the same time and are logged too
    const events = () => sql(`SELECT count(*) FROM event e JOIN users u ON u.uuid = e.act_user_uuid WHERE u.email = '${user.A.account.email}'`);
    const states = (targets) => Promise.all(targets.map(state));

    const item = async (device) => (await device.ok("POST", "/api/ciphers",
        { type: 2, name: encrypted("item"), secureNote: { type: 0 } })).id;
    const attachmentTarget = (parent, file, url) => ({ kind: "attachment", parent, file, url: `/api${url}`, absent: 400,
        key: `attachments/${parent}/${file}`, path: `/api/ciphers/${parent}/attachment/${file}` });
    const attachmentData = { key: KEY, fileName: FILE_NAME, fileSize: SMALL };
    const sendData = { type: 1, authType: 2, key: KEY, name: encrypted("Send"), file: { fileName: FILE_NAME }, fileLength: SMALL,
        deletionDate: new Date(Date.now() + 7 * 24 * 3600 * 1000).toISOString(), disabled: false };
    const reserve = {
        async attachment(device, { parent, size = SMALL } = {}) {
            parent ??= await item(device);
            const { url, attachmentId } = await device.ok("POST", `/api/ciphers/${parent}/attachment/v2`, { ...attachmentData, fileSize: size });
            return attachmentTarget(parent, attachmentId, url);
        },
        async send(device, { size = SMALL } = {}) {
            const { url, sendResponse: { id: parent, file: { id: file } } } = await device.ok("POST", "/api/sends/file/v2", { ...sendData, fileLength: size });
            return { kind: "send", parent, file, url: `/api${url}`, absent: 404, key: `sends/${parent}/${file}`, path: `/api/sends/${parent}` };
        },
    };
    const upload = (device, target, content) => device.upload(target.url, FILE_NAME, content);
    const remove = (device, target) => device.call("DELETE", target.path);
    async function uploaded(device, kind, parent) {
        const target = await reserve[kind](device, { parent });
        ok(await upload(device, target, fill("o")));
        return target;
    }
    async function organization(device) {
        const { id } = await device.ok("POST", "/api/organizations", {
            name: "Recovery", billingEmail: device.account.email, collectionName: encrypted("collection"), key: KEY, planType: 0,
            keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("org private key") },
        });
        const { data: [{ id: collection }] } = await device.ok("GET", `/api/organizations/${id}/collections`);
        const cipher = async () => (await device.ok("POST", "/api/ciphers/create", { collectionIds: [collection],
            cipher: { type: 2, name: encrypted("item"), secureNote: { type: 0 }, organizationId: id } })).id;
        return { id, collection, cipher };
    }
    // Interrupts A at a statement, and returns the answer once that has happened
    async function interrupted(mode, statement, action, options, { proxy } = A) {
        const fault = proxy.interrupt(mode, statement, options);
        try {
            const answer = await action();
            assert.ok(fault.fired, `${statement} was interrupted`);
            return answer;
        } finally {
            proxy.clear();
        }
    }
    const KINDS = Object.keys(reserve);
    // The transaction after the publication: its first statement, how many like it the upload has sent before, and the same
    // for its commit
    const PROOF = {
        attachment: { lock: /^WITH selected AS MATERIALIZED/, locks: 1, commits: 1 },
        legacy: { lock: /^WITH selected AS MATERIALIZED/, locks: 1, commits: 1 },
        send: { lock: /FROM "sends".* FOR UPDATE/s, locks: 0, commits: 0 },
    };
    const GONE = { attachment: /Attachment doesn't exist/, send: /Resource not found/ };
    const messageOf = ({ body }) => body?.message ?? JSON.stringify(body);
    function unavailable(answer, what) {
        assert.equal(answer.status, 503, `${what}: ${answer.status} ${JSON.stringify(answer.body)}`);
        assert.equal(answer.headers["retry-after"], "5", what);
        assert.deepEqual(answer.body, { error: "temporarily_unavailable" }, what);
    }
    function refused(answer, target, what) {
        assert.equal(answer.status, target.absent, `${what}: ${JSON.stringify(answer.body)}`);
        assert.match(messageOf(answer), GONE[target.kind], what);
    }
    // Starts an upload on A and returns when it is past its checks and has published nothing. With S3 its request has
    // arrived and isn't handled yet.
    async function held(device, target, content, operation = "PUT") {
        const fault = store ? store.hold(operation, target.key)
            : A.proxy.interrupt("hold-after", target.kind === "attachment" ? /^COMMIT/ : /FROM "sends"/);
        const answer = upload(device.A, target, content).catch(() => undefined);
        await (store ? fault.arrived() : fault.held);
        return { answer, release: (outcome) => fault.release(outcome), handled: () => fault.item.status };
    }
    // The same, but in the middle of writing a local file. The process is stopped, as nothing else holds a write there.
    // Returns the target too, as the signal can come too late.
    async function stopped(device, kind, letter) {
        for (let attempt = 1; attempt <= 5; attempt++) {
            const target = await reserve[kind](device.A, { size: LARGE });
            const before = new Set(staged());
            const answer = upload(device.A, target, fill(letter, LARGE)).catch(() => undefined);
            const deadline = Date.now() + 15_000;
            while (!staged().some((path) => !before.has(path) && statSync(path, { throwIfNoEntry: false })?.size)) {
                assert.ok(Date.now() < deadline, "the write starts");
                await new Promise(setImmediate);
            }
            A.server.signal("SIGSTOP");
            await new Promise((resolve) => setTimeout(resolve, 20));
            if (!object(target)) return { target, answer, release: () => A.server.signal("SIGCONT"), file: staged().find((path) => !before.has(path)) };
            A.server.signal("SIGCONT");
            ok(await answer);
        }
        assert.fail("INCONCLUSIVE: each upload was complete before it could be stopped");
    }
    // A link to download it, which needs the row only
    async function grant(device, { kind, file, path }) {
        let url;
        if (kind === "attachment") ({ url } = await device.ok("GET", path));
        else {
            const { accessId } = await device.ok("GET", path);
            const { access_token: token } = ok(await device.recorder.call("recipient", "POST", "/identity/connect/token", {
                form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: accessId } }));
            ({ url } = ok(await device.recorder.call("recipient", "POST", `/api/sends/access/file/${file}`, { token })));
        }
        // The domain of the deployment stands for whichever replica gets the request
        return store ? url : url.replace("http://localhost", B.server.url);
    }
    const download = async (url) => {
        const response = await fetch(url);
        return { status: response.status, bytes: Buffer.from(await response.arrayBuffer()) };
    };
    // What the hub sends because of `action`, as types
    async function told(hub, action) {
        await hub.throughKeepAlive();
        const answer = await action();
        const messages = await hub.throughKeepAlive();
        return { answer, types: messages.flatMap((message) => message[4]?.[0]?.Type ?? []) };
    }
    // Refuses the requests of the operations to S3 while `action` runs
    async function refusing(outcome, operations, action) {
        store.refuse = (operation) => operations.includes(operation) ? outcome : undefined;
        try {
            return await action();
        } finally {
            store.refuse = undefined;
        }
    }
    // Each leftover can be removed twice, also by two at once
    async function removeTwice(target) {
        if (store) {
            const answers = await Promise.all([1, 2].map(() => store.store.request("DELETE", target.key)));
            assert.deepEqual(answers.map(({ status }) => status), [204, 204]);
        } else for (let i = 0; i < 2; i++) rmSync(join(root, target.key), { force: true });
    }
    const rotation = (device, { folders = [], sends = [], ciphers = [] }) => device.ok("GET", "/api/sync?excludeDomains=true").then(({ profile }) => {
        const { email } = device.account;
        return () => device.call("POST", "/api/accounts/key-management/rotate-user-account-keys", {
            oldMasterKeyAuthenticationHash: PASSWORD_HASH,
            accountUnlockData: {
                masterPasswordUnlockData: {
                    kdfType: 0, kdfIterations: 600_000, email, masterPasswordSalt: email, masterPasswordHint: null,
                    masterKeyAuthenticationHash: PASSWORD_HASH, masterKeyEncryptedUserKey: encrypted("new account key"),
                },
                emergencyAccessUnlockData: [], organizationAccountRecoveryUnlockData: [], passkeyUnlockData: [],
                deviceKeyUnlockData: [], v2UpgradeToken: null,
            },
            accountKeys: {
                userKeyEncryptedAccountPrivateKey: encrypted("private key under the new account key"),
                accountPublicKey: profile.accountKeys?.publicKeyEncryptionKeyPair.publicKey ?? profile.publicKey,
            },
            accountData: { folders, ciphers, sends },
        });
    });
    // VW_FAULT_DRILLS is a regular expression for the names of those to run, to work on some of them
    const chosen = new RegExp(process.env.VW_FAULT_DRILLS ?? "");
    const drill = (name, options, run = options) => t.test(name, { timeout: 60_000, ...(run !== options && options),
        ...(!chosen.test(name) && { skip: "not in VW_FAULT_DRILLS" }) }, run);
    const s3Only = { skip: !S3 && "needs the S3 stub to hold a request" };
    const unprivileged = { skip: !S3 && process.getuid?.() === 0 && "folder permissions don't stop root" };
    // They have servers of their own, and take as long as the repetition of the check does. What they need of the two
    // replicas is prepared here, as the other drills interrupt those
    const owner = (await newAccount()).B;
    const prepared = { owner, attachment: await reserve.attachment(owner), send: await reserve.send(owner) };
    const startup = drill("13. the startup check", { timeout: 90_000 }, (t) => startupDrills(t, {
        root, release, prepared, unavailable, fill, upload,
        settings: (site, name, content) => managed(site, name, content, `${lab.db.url(site, "recovery")}&sslmode=disable`) }));

    await drill("17. a reservation whose commit is lost", async () => {
        const parent = await item(user.A);
        for (const [kind, method, path, body, rows] of [
            ["attachment", "POST", `/api/ciphers/${parent}/attachment/v2`, attachmentData, `SELECT id FROM attachments WHERE cipher_uuid = '${parent}'`],
            ["send", "POST", "/api/sends/file/v2", sendData, `SELECT s.uuid FROM sends s JOIN users u ON u.uuid = s.user_uuid WHERE u.email = '${user.A.account.email}'`],
        ]) {
            for (const mode of ["cut", "cut-after"]) {
                const answer = await interrupted(mode, /^COMMIT/, () => user.A.call(method, path, body));
                assert.ok(answer.status >= 400);
                const found = await sql(rows);
                if (mode === "cut") {
                    assert.equal(found, "", "rolled back");
                    continue;
                }
                // The client has no ID for it. It is listed, and the other replica deletes it
                assert.match(found, /^[\da-f-]+$/);
                const target = kind === "attachment" ? attachmentTarget(parent, found, "") : { path: `/api/sends/${found}`, absent: 404 };
                ok(await remove(user.B, target));
                ok(await remove(user.A, target), target.absent);
                assert.equal(await sql(rows), "");
            }
        }
    });

    // How an upload is published, with the smallest size for it
    const publications = S3 ? [["PUT", SMALL], ["COMPLETE", MULTIPART]] : [["rename", SMALL]];

    await drill("1, 17. the database fails when an upload is confirmed", async () => {
        for (const kind of KINDS) {
            const { lock, locks, commits } = PROOF[kind];
            for (const [mode, statement, skip] of [["fail", lock, locks], ["cut", lock, locks], ["cut", /^COMMIT/, commits], ["cut-after", /^COMMIT/, commits]]) {
                const target = await reserve[kind](user.A);
                const before = await row(target);
                unavailable(await interrupted(mode, statement, () => upload(user.A, target, fill("p")), { skip }), `${kind}, ${mode} ${statement}`);
                assert.equal(await state(target), "Valid", "the file stays, as its row may be there");
                assert.deepEqual(object(target), fill("p"));
                assert.equal(await row(target), before);
                assert.deepEqual(deletesOf(target), []);
                assert.match(ok(await upload(user.B, target, fill("q")), 400).message, /already been uploaded/);
                ok(await remove(user.B, target));
                ok(await remove(user.A, target), target.absent);
                assert.equal(await state(target), "Gone");
            }
        }
    });

    await drill("1. another transaction locks the row for longer than the lock timeout", async () => {
        // At the same time, each on a replica of its own
        await Promise.all(KINDS.map(async (kind, i) => {
            const site = ["A", "B"][i];
            const { proxy } = replicas[site];
            const { lock, locks } = PROOF[kind];
            const target = await reserve[kind](user[site]);
            const fault = proxy.interrupt("hold", lock, { skip: locks });
            try {
                const answer = upload(user[site], target, fill("p"));
                await fault.held;
                const table = kind === "attachment" ? "ciphers" : "sends";
                const blocker = lab.db.sql(`BEGIN; SELECT 1 FROM ${table} WHERE uuid = '${target.parent}' FOR UPDATE; SELECT pg_sleep(7); COMMIT`,
                    { database: "recovery", application: `blocker-${kind}`, timeout: 12_000 });
                await until("the row is locked", async () => await sql(
                    `SELECT 1 FROM pg_stat_activity WHERE application_name = 'blocker-${kind}' AND wait_event = 'PgSleep'`) === "1");
                proxy.clear();
                unavailable(await answer, kind);
                assert.equal(await state(target), "Valid");
                assert.deepEqual(deletesOf(target), []);
                await blocker;
            } finally {
                proxy.clear();
            }
            ok(await remove(user.B, target));
            assert.equal(await state(target), "Gone");
        }));
    });

    await drill("2. the file of an upload to a deleted row can't be removed", unprivileged, async () => {
        for (const kind of KINDS) {
            for (const [operation, size] of publications) {
                for (const outcome of S3 ? ["error", "denied"] : ["denied"]) {
                    const target = await reserve[kind](user.A, { size });
                    const write = await held(user, target, fill("c", size), operation);
                    ok(await remove(user.B, target));
                    const proof = A.proxy.interrupt("hold", PROOF[kind].lock);
                    write.release();
                    await proof.held;
                    assert.equal(await state(target), "Unreferenced");
                    assert.deepEqual(object(target), fill("c", size));
                    const finish = async () => {
                        A.proxy.clear();
                        return write.answer;
                    };
                    let answer;
                    if (S3) answer = await refusing(outcome, ["DELETE"], finish);
                    else {
                        chmodSync(folderOf(target), 0o500);
                        try {
                            answer = await finish();
                        } finally {
                            chmodSync(folderOf(target), 0o700);
                        }
                    }
                    if (outcome === "error") unavailable(answer, kind);
                    else refused(answer, target, kind);
                    assert.match(A.server.log, new RegExp(`${target.parent}/${target.file} was deleted while it was stored, and its file could not be removed`));
                    assert.equal(await state(target), "Unreferenced");
                    await removeTwice(target);
                    assert.equal(await state(target), "Gone");
                }
            }
        }
    });

    await drill("3. the parts of a failed upload can't be removed", s3Only, async () => {
        for (const kind of KINDS) {
            for (const [outcome, abort] of [["error", "denied"], ["denied", "error"]]) {
                const target = await reserve[kind](user.A, { size: MULTIPART });
                const write = await held(user, target, fill("m", MULTIPART), "PART");
                const answer = await refusing(abort, ["ABORT"], async () => {
                    write.release(outcome);
                    return write.answer;
                });
                // The answer is that of the part
                if (outcome === "error") unavailable(answer, kind);
                else ok(answer, 400);
                assert.equal(await state(target), "Reserved");
                assert.deepEqual(staged(), [target.key]);
                ok(await upload(user.B, target, fill("n", MULTIPART)));
                assert.equal(await state(target), "Valid");
                assert.deepEqual(staged(), [target.key], "an upload leaves the parts of another one");
                const [{ uploadId }] = await store.store.uploads(target.key);
                const aborted = await Promise.all([1, 2].map(() => store.store.request("DELETE", target.key, { query: { uploadId } })));
                assert.deepEqual(aborted.map(({ status }) => status).sort(), [204, 404]);
                assert.equal(await state(target), "Valid");
                ok(await remove(user.A, target));
            }
        }
    });

    // Without S3 only a stopped process is past the look for an existing file, and has not published
    await drill("5, 14. an upload that is published after another one was acknowledged", async () => {
        const staging = S3 ? publications.map(([operation, size]) => async (kind) => {
            const target = await reserve[kind](user.A, { size });
            return { target, size, ...await held(user, target, fill("1", size), operation) };
        }) : [async (kind) => ({ size: LARGE, ...await stopped(user, kind, "1") })];
        for (const kind of KINDS) {
            for (const start of staging) {
                for (const killed of [false, true]) {
                    const write = await start(kind);
                    const { target, size } = write;
                    assert.equal(await state(target), "Reserved", "nothing is at the key");
                    if (killed) await A.kill();
                    ok(await upload(user.B, target, fill("2", size)));
                    const before = await row(target);
                    if (!killed || S3) write.release();
                    if (killed) await write.answer;
                    else assert.match(ok(await write.answer, 400).message, /already been uploaded/);
                    if (S3) assert.equal(await until("the store has handled the late request", write.handled), 412);
                    assert.equal(await state(target), "Valid");
                    assert.deepEqual(object(target), fill("2", size));
                    assert.equal(await row(target), before);
                    assert.deepEqual(deletesOf(target), []);
                    // What a killed process leaves is not at the key, and removing it changes nothing
                    const left = killed && (!S3 || size === MULTIPART) ? 1 : 0;
                    assert.equal(staged().length, left);
                    if (S3 && left) {
                        const [{ uploadId }] = await store.store.uploads(target.key);
                        for (const status of [204, 404]) assert.equal((await store.store.request("DELETE", target.key, { query: { uploadId } })).status, status);
                    } else if (left) for (let i = 0; i < 2; i++) rmSync(write.file, { force: true });
                    assert.equal(await state(target), "Valid");
                    ok(await remove(user.A, target));
                    assert.equal(await state(target), "Gone");
                }
            }
        }
    });

    await drill("6. an upload of a wrong size changes nothing", async (t) => {
        const hub = await user.A.hub(t);
        const { cipher } = await organization(user.A);
        for (const kind of KINDS) {
            for (const size of [SMALL - 1, SMALL + 1, SMALL + TOO_LARGE]) {
                const target = await reserve[kind](user.A, { parent: kind === "attachment" ? await cipher() : undefined });
                const [before, logged] = [await row(target), await events()];
                const wrong = /size (mismatch \(expected 1024, got \d+\)|does not match)/;
                const first = await told(hub, () => upload(user.A, target, fill("w", size)));
                assert.match(messageOf(first.answer), wrong);
                assert.equal(await state(target), "Reserved");

                // It looks at its row, or for its file, before the other one is acknowledged, and continues after
                const gate = kind === "send" && S3 ? store.hold("HEAD", target.key, { answered: true }) : A.proxy.interrupt("hold", /FROM "(attachments|sends)"/);
                const second = await told(hub, async () => {
                    const answer = upload(user.A, target, fill("w", size));
                    await (gate.arrived?.() ?? gate.held);
                    ok(await upload(user.B, target, fill("v")));
                    gate.release();
                    return answer;
                });
                A.proxy.clear();
                assert.match(ok(second.answer, 400).message, kind === "send" && !S3 ? /already been uploaded/ : wrong);
                assert.deepEqual([...first.types, ...second.types], []);
                assert.equal(await state(target), "Valid");
                assert.deepEqual(object(target), fill("v"));
                assert.equal(await row(target), before);
                assert.deepEqual(deletesOf(target), []);
                assert.equal(await events(), logged);
                ok(await remove(user.B, target));
            }
        }
    });

    await drill("7, 19. an upload that is published after its row was deleted", async () => {
        for (const kind of KINDS) {
            for (const [operation, size] of publications) {
                for (const killed of [false, true]) {
                    const target = await reserve[kind](user.A, { size });
                    const link = await grant(user.B, target);
                    assert.equal((await download(link)).status, 404);
                    const write = await held(user, target, fill("l", size), operation);
                    ok(await remove(user.B, target));
                    assert.equal(await state(target), "Gone");
                    const proof = A.proxy.interrupt("hold", PROOF[kind].lock);
                    write.release();
                    await proof.held;
                    const published = performance.now();
                    assert.equal(await state(target), "Unreferenced");
                    // L1: with a link from before the deletion it can be read until it is removed
                    assert.deepEqual(await download(link), { status: 200, bytes: fill("l", size) });
                    ok(await user.B.call("GET", target.path), target.absent);
                    if (killed) {
                        await A.kill();
                        A.proxy.clear();
                        await write.answer;
                        assert.equal(await state(target), "Unreferenced");
                        assert.equal((await download(link)).status, 200);
                        if (S3) {
                            store.now = Date.now() + 301_000;
                            assert.equal((await download(link)).status, 403, "the link expires");
                            store.now = undefined;
                        }
                        ok(await remove(user.B, target), target.absent);
                        await removeTwice(target);
                    } else {
                        A.proxy.clear();
                        refused(await write.answer, target, kind);
                        lab.event("published-after-deletion", { kind, operation, readableMs: Math.round(performance.now() - published) });
                    }
                    assert.equal(await state(target), "Gone");
                    assert.equal((await download(link)).status, 404);
                }
            }
        }
    });

    await drill("19. S3 handles the upload of a killed process after the deletion", s3Only, async () => {
        for (const kind of KINDS) {
            for (const [operation, size] of publications) {
                const target = await reserve[kind](user.A, { size });
                const write = await held(user, target, fill("l", size), operation);
                await A.kill();
                await write.answer;
                ok(await remove(user.B, target));
                write.release();
                assert.equal(await until("the store has handled the late request", write.handled), 200);
                assert.equal(await state(target), "Unreferenced");
                await removeTwice(target);
                assert.equal(await state(target), "Gone");
            }
        }
    });

    await drill("8. the quota and uploads at the same time", async () => {
        const own = await newAccount();
        const used = () => sql(`SELECT coalesce(sum(file_size), 0) FROM attachments a JOIN ciphers c ON c.uuid = a.cipher_uuid
            JOIN users u ON u.uuid = c.user_uuid WHERE u.email = '${own.A.account.email}'`).then(Number);
        const [first, second] = [await reserve.attachment(own.A), await reserve.attachment(own.A)];
        assert.equal(await used(), 2 * SMALL);
        const write = await held(own, first, fill("q"));
        ok(await upload(own.B, second, fill("q")));
        assert.equal(await used(), 2 * SMALL);
        write.release();
        ok(await write.answer);
        assert.deepEqual([await state(first), await state(second), await used()], ["Valid", "Valid", 2 * SMALL]);

        // L6: two reservations that were both checked before either was written
        for (const kind of KINDS) {
            const limit = LIMIT_KB * 1024;
            await reserve[kind](own.A, { size: limit - 5 * SMALL });
            const faults = [A, B].map(({ proxy }) => proxy.interrupt("hold", kind === "attachment" ? /INSERT INTO "attachments"/ : /INSERT INTO "sends"/));
            const parents = kind === "attachment" ? [await item(own.A), await item(own.B)] : [];
            const size = 3 * SMALL;
            const both = [own.A, own.B].map((device, i) => reserve[kind](device, { size, parent: parents[i] }));
            await Promise.all(faults.map(({ held }) => held));
            for (const { proxy } of [A, B]) proxy.clear();
            const targets = await Promise.all(both);
            await assert.rejects(reserve[kind](own.B, { size }), /400/);
            lab.event("quota-overshoot", { kind, limit, bytes: (kind === "attachment" ? await used() : limit - 5 * SMALL + 2 * size) - limit });
            if (kind === "attachment") {
                // An owner who is over the limit uploads nothing until something is deleted
                const before = await used();
                for (const target of targets) assert.match(ok(await upload(own.A, target, fill("q", size)), 400).message, /limit/);
                assert.deepEqual([...await states(targets), await used()], ["Reserved", "Reserved", before]);
                ok(await remove(own.A, targets.pop()));
            }
            for (const target of targets) {
                ok(await upload(own.A, target, fill("q", size)));
                assert.equal(await state(target), "Valid");
            }
        }
        assert.equal(await used(), LIMIT_KB * 1024, "an upload neither adds to a sum nor takes from it");
    });

    await drill("9. the legacy share of an attachment", async (t) => {
        const hub = await user.A.hub(t);
        const old = await uploaded(user.A, "attachment");
        const before = await row(old);
        const share = (device) => {
            const multipart = new FormData();
            multipart.append("key", KEY);
            multipart.append("data", new Blob([fill("n")]), FILE_NAME);
            return device.call("POST", `${old.path}/share`, undefined, { multipart });
        };
        const { answer, types } = await told(hub, () => Promise.all([share(user.A), share(user.A), share(user.B)]));
        for (const one of answer) {
            assert.equal(ok(one, 400).message, "Sharing an attachment through this request is not supported in high-availability mode.");
        }
        assert.deepEqual(types, []);
        assert.deepEqual([await row(old), await state(old)], [before, "Valid"]);
        assert.equal(await sql(`SELECT count(*) FROM attachments WHERE cipher_uuid = '${old.parent}'`), "1");
    });

    const legacyUpload = (device, parent, content) => {
        const multipart = new FormData();
        multipart.append("key", KEY);
        multipart.append("data", new Blob([content]), FILE_NAME);
        return device.call("POST", `/api/ciphers/${parent}/attachment`, undefined, { multipart });
    };
    const revision = () => sql(`SELECT updated_at FROM users WHERE email = '${user.A.account.email}'`);

    await drill("10. an upload killed between its stages", async () => {
        // The attachment that a legacy upload created, which has no reservation
        async function start(kind, content) {
            if (kind !== "legacy") {
                const target = await reserve[kind](user.A);
                return { find: () => target, run: () => upload(user.A, target, content) };
            }
            const parent = await item(user.A);
            return { find: async () => attachmentTarget(parent, await sql(`SELECT id FROM attachments WHERE cipher_uuid = '${parent}'`), `/ciphers/${parent}/attachment/`),
                run: () => legacyUpload(user.A, parent, content) };
        }
        async function killedAt(mode, skip, run) {
            const fault = A.proxy.interrupt(mode, /^COMMIT/, { skip });
            const pending = run().catch(() => undefined);
            await fault.held;
            await A.kill();
            A.proxy.clear();
            await pending;
        }
        // After the checks, and before anything is staged
        for (const kind of ["attachment", "legacy"]) {
            const { find, run } = await start(kind, fill("k"));
            await killedAt("hold-after", 0, run);
            const target = await find();
            assert.equal(await state(target), "Reserved", kind);
            assert.deepEqual(staged(), []);
            if (kind === "attachment") {
                ok(await upload(user.B, target, fill("r")));
                assert.equal(await state(target), "Valid");
            }
            ok(await remove(user.B, target));
            assert.equal(await state(target), "Gone");
        }
        // Before the commit that confirms it, and after it but before the hint, the event and the answer
        for (const kind of Object.keys(PROOF)) {
            for (const mode of ["hold", "hold-after"]) {
                const { find, run } = await start(kind, fill("k"));
                const before = await revision();
                await killedAt(mode, PROOF[kind].commits, run);
                const target = await find();
                assert.equal(await state(target), "Valid", `${kind}, ${mode}`);
                assert.deepEqual(object(target), fill("k"));
                if (kind === "send") assert.equal(await revision() !== before, mode === "hold-after", "the revision is part of the confirmation");
                if (kind !== "legacy") assert.match(ok(await upload(user.B, target, fill("r")), 400).message, /already been uploaded/);
                ok(await remove(user.B, target));
                ok(await remove(user.B, target), target.absent);
                assert.equal(await state(target), "Gone");
            }
        }
    });

    await drill("15. an upload whose row is deleted meanwhile", async () => {
        const own = await newAccount();
        const password = { masterPasswordHash: PASSWORD_HASH };
        for (const [kind, removal] of [
            ["attachment", (target) => remove(own.B, target)],
            ["attachment", ({ parent }) => own.B.call("DELETE", `/api/ciphers/${parent}`)],
            ["attachment", () => own.B.call("POST", "/api/ciphers/purge", password)],
            ["send", (target) => remove(own.B, target)],
        ]) {
            for (const [operation, size] of publications) {
                const target = await reserve[kind](own.A, { size });
                const write = await held(own, target, fill("d", size), operation);
                ok(await removal(target));
                write.release();
                refused(await write.answer, target, `${kind} ${removal}`);
                assert.equal(await state(target), "Gone");
                assert.deepEqual(staged(), []);
            }
        }
    });

    await drill("16. an upload whose item is changed meanwhile", async () => {
        const own = await newAccount();
        const { id: organizationId, collection } = await organization(own.A);
        const wrapped = encrypted("file key under another key");
        const body = ({ parent, file }) => ({ id: parent, type: 2, name: encrypted("changed"), secureNote: { type: 0 },
            attachments2: { [file]: { fileName: FILE_NAME, key: wrapped } } });
        const folder = (await own.A.ok("POST", "/api/folders", { name: encrypted("folder") })).id;
        for (const [change, key] of [
            [(target) => own.B.call("PUT", `/api/ciphers/${target.parent}/partial`, { folderId: folder, favorite: true }), KEY],
            [(target) => own.B.call("PUT", `/api/ciphers/${target.parent}/share`, { collectionIds: [collection], cipher: { ...body(target), organizationId } }), wrapped],
            // Last, as it ends the sessions
            [(target) => rotation(own.B, { ciphers: [body(target)], folders: [{ id: folder, name: encrypted("folder") }] }).then((rotate) => rotate()), wrapped],
        ]) {
            const target = await reserve.attachment(own.A);
            const write = await held(own, target, fill("t"));
            ok(await change(target));
            write.release();
            ok(await write.answer);
            assert.equal(await state(target), "Valid");
            assert.deepEqual(object(target), fill("t"));
            assert.equal(await sql(`SELECT akey FROM attachments WHERE id = '${target.file}'`), key, "the upload doesn't bring the earlier key back");
            if (key === KEY) ok(await own.B.call("DELETE", `/api/ciphers/${target.parent}`));
        }
    });

    await drill("16. an item that its uploader can't lock any more, with its attachment", async () => {
        // No request moves an item to another account. The row still promises the file, so it has to stay
        const [own, other] = [await newAccount(), await newAccount()];
        const target = await reserve.attachment(own.A);
        const write = await held(own, target, fill("t"));
        await sql(`UPDATE ciphers SET user_uuid = (SELECT uuid FROM users WHERE email = '${other.A.account.email}') WHERE uuid = '${target.parent}'`);
        write.release();
        unavailable(await write.answer, "without the item");
        assert.equal(await state(target), "Valid");
        assert.deepEqual(deletesOf(target), []);
        ok(await remove(other.B, target));
        assert.equal(await state(target), "Gone");
    });

    await drill("17. each dependency of a request", async () => {
        const parent = await item(user.A);
        const reservation = { attachment: () => user.A.call("POST", `/api/ciphers/${parent}/attachment/v2`, attachmentData),
            send: () => user.A.call("POST", "/api/sends/file/v2", sendData) };
        const targets = { attachment: await reserve.attachment(user.A, { parent }), send: await reserve.send(user.A) };
        const rows = () => sql("SELECT (SELECT string_agg(a::text, '|' ORDER BY id) FROM attachments a), (SELECT string_agg(s::text, '|' ORDER BY uuid) FROM sends s)");
        const before = await rows();
        for (const [what, kind, request, statement, skip = 0] of [
            ["the sum of a reservation", "attachment", "reserve", /^SELECT sum\(/i],
            ["the sum of a reservation", "send", "reserve", /^SELECT .*FROM "sends"/s],
            ["the insertion", "attachment", "reserve", /INSERT INTO "attachments"/],
            ["the reservation", "attachment", "upload", /FROM "attachments"/],
            ["the cipher", "attachment", "upload", /FROM "ciphers"/],
            ["the start of the checks", "attachment", "upload", /^BEGIN/],
            ["the lock", "attachment", "upload", PROOF.attachment.lock],
            ["the reservation under the lock", "attachment", "upload", /FROM "attachments"/, 1],
            ["the sum of an upload", "attachment", "upload", /^SELECT sum\(/i],
            ["the commit of the checks", "attachment", "upload", /^COMMIT/],
            ["the Send", "send", "upload", /FROM "sends"/],
            ["the attachment", "attachment", "remove", /FROM "attachments"/],
            ["the Send", "send", "remove", /FROM "sends"/],
        ]) {
            const target = targets[kind];
            const action = { reserve: reservation[kind], upload: () => upload(user.A, target, fill("f")), remove: () => remove(user.A, target) }[request];
            unavailable(await interrupted("fail", statement, action, { skip }), `${what} of the ${kind}, ${request}`);
            assert.equal(await state(target), "Reserved");
            assert.equal(await rows(), before, what);
        }
        if (!S3) return;
        for (const kind of KINDS) {
            for (const [operation, size] of publications) {
                const target = await reserve[kind](user.A, { size });
                const line = await row(target);
                for (const [outcome, operations, status] of [["error", ["HEAD"], 503], ["error", [operation], 503], ["conflict", [operation], 503],
                    ...["contended", "undecided", "no bucket, 409", "broken", "no bucket, 500"].map((outcome) => [outcome, [operation], 503]),
                    ["unsupported", [operation], 400], ["denied", [operation], 400]]) {
                    const answer = await refusing(outcome, operations, () => upload(user.A, target, fill("f", size)));
                    if (status === 503) unavailable(answer, `${kind} ${operation} ${outcome}`);
                    else ok(answer, status);
                    assert.deepEqual([await state(target), await row(target), staged(), deletesOf(target)], ["Reserved", line, [], []]);
                }
                ok(await upload(user.B, target, fill("f", size)));
                assert.equal(await state(target), "Valid");
            }
        }
    });

    // Each way to delete files, as `{ targets, first, remove }`. `first` are those that the first transaction removes.
    const deletions = {
        async attachment() {
            const target = await uploaded(user.A, "attachment");
            return { targets: [target], remove: (site) => remove(user[site], target) };
        },
        async send() {
            const target = await uploaded(user.A, "send");
            return { targets: [target], remove: (site) => remove(user[site], target) };
        },
        async cipher() {
            const target = await uploaded(user.A, "attachment");
            return { targets: [target], remove: (site) => user[site].call("DELETE", `/api/ciphers/${target.parent}`) };
        },
        async "several ciphers"() {
            const targets = [await uploaded(user.A, "attachment"), await uploaded(user.A, "attachment")];
            return { targets, remove: (site) => user[site].call("DELETE", "/api/ciphers", { ids: targets.map(({ parent }) => parent) }) };
        },
        async "personal purge"() {
            const own = await newAccount();
            const targets = [await uploaded(own.A, "attachment"), await uploaded(own.A, "attachment")];
            return { targets, repeats: true, remove: (site) => own[site].call("POST", "/api/ciphers/purge", { masterPasswordHash: PASSWORD_HASH }) };
        },
        async "organization purge"() {
            const { id, cipher } = await organization(user.A);
            const targets = [await uploaded(user.A, "attachment", await cipher()), await uploaded(user.A, "attachment", await cipher())];
            return { targets, repeats: true, remove: (site) => user[site].call("POST", `/api/ciphers/purge?organizationId=${id}`, { masterPasswordHash: PASSWORD_HASH }) };
        },
        async organization() {
            const { id, cipher } = await organization(user.A);
            const targets = [await uploaded(user.A, "attachment", await cipher()), await uploaded(user.A, "attachment", await cipher())];
            return { targets, cascade: true, remove: (site) => user[site].call("DELETE", `/api/organizations/${id}`, { masterPasswordHash: PASSWORD_HASH }) };
        },
        async account() {
            const own = await newAccount();
            const targets = [await uploaded(own.A, "send"), await uploaded(own.A, "attachment")];
            return { targets, cascade: true, remove: (site) => own[site].call("DELETE", "/api/accounts", { masterPasswordHash: PASSWORD_HASH }) };
        },
    };
    const only = (all, found) => assert.deepEqual([...new Set(all)].sort(), [...found].sort());

    await drill("11, 12. each deletion whose commit is lost", async () => {
        for (const [name, prepare] of Object.entries(deletions)) {
            for (const mode of ["cut", "cut-after"]) {
                const { targets, remove, cascade, repeats } = await prepare();
                const answer = await interrupted(mode, /^COMMIT/, () => remove("A"));
                assert.ok(answer.status >= 400, `${name}, ${mode}`);
                assert.deepEqual(targets.flatMap(deletesOf), [], "no bytes are removed without a commit that is known");
                const after = await states(targets);
                lab.event("deletion-interrupted", { name, mode, status: answer.status, states: after });
                if (mode === "cut") {
                    only(after, ["Valid"]);
                    ok(await remove("B"));
                    only(await states(targets), ["Gone"]);
                    continue;
                }
                // The bytes stay when the outcome is unknown. Never a row without its bytes
                only(after, cascade ? ["Unreferenced", "Valid"] : ["Unreferenced"]);
                const again = await remove("B");
                if (cascade || repeats) ok(again);
                else assert.ok([400, 404].includes(again.status), `${name} isn't found again: ${again.status}`);
                only(await states(targets), cascade ? ["Gone", "Unreferenced"] : ["Unreferenced"]);
            }
        }
    });

    await drill("11. each deletion killed before its bytes, and after them but before its hint", s3Only, async () => {
        for (const [name, prepare] of Object.entries(deletions)) {
            for (const answered of [false, true]) {
                const { targets, remove, cascade, repeats } = await prepare();
                const gate = store.hold("DELETE", "", { answered });
                const pending = remove("A").catch(() => undefined);
                await gate.arrived();
                await A.kill();
                gate.release("discard");
                await pending;
                const after = await states(targets);
                lab.event("deletion-killed", { name, answered, states: after });
                only(after, [...new Set([answered ? "Gone" : "Unreferenced",
                    ...(targets.length > 1 ? [cascade ? "Valid" : "Unreferenced"] : [])])]);
                const again = await remove("B");
                if (cascade || repeats) ok(again);
                else assert.ok([400, 404].includes(again.status));
                assert.ok((await states(targets)).every((found) => ["Gone", "Unreferenced"].includes(found)));
            }
        }
    });

    await drill("11. a deletion whose bytes can't be removed", unprivileged, async (t) => {
        const hub = await user.A.hub(t);
        const { cipher } = await organization(user.A);
        for (const outcome of S3 ? ["error", "denied"] : ["denied"]) {
            for (const [kind, types, removal] of [
                ["attachment", [0], (target) => remove(user.A, target)],
                ["attachment", [2], ({ parent }) => user.A.call("DELETE", `/api/ciphers/${parent}`)],
                ["send", [14], (target) => remove(user.A, target)],
            ]) {
                const target = await uploaded(user.A, kind, kind === "attachment" ? await cipher() : undefined);
                const logged = Number(await events());
                const run = () => told(hub, () => removal(target));
                let result;
                if (S3) result = await refusing(outcome, ["DELETE"], run);
                else {
                    chmodSync(folderOf(target), 0o500);
                    try {
                        result = await run();
                    } finally {
                        chmodSync(folderOf(target), 0o700);
                    }
                }
                if (outcome === "error") unavailable(result.answer, kind);
                else ok(result.answer, 400);
                assert.equal(await state(target), "Unreferenced");
                assert.deepEqual(result.types, types, "the deletion is committed, so the other devices are told");
                if (kind === "attachment") assert.ok(Number(await events()) > logged, "and it is logged");
                ok(await remove(user.B, target), target.absent);
                await removeTwice(target);
                assert.equal(await state(target), "Gone");
            }
        }
    });

    await drill("12. bytes that are removed before their row", async () => {
        for (const kind of KINDS) {
            const target = await uploaded(user.A, kind);
            const before = await row(target);
            // No path does this. It is why none may
            await removeTwice(target);
            const answer = await interrupted("cut", /^COMMIT/, () => remove(user.A, target));
            assert.ok(answer.status >= 400);
            assert.deepEqual([await state(target), await row(target)], ["Reserved", before], "a row that promises a file that is lost");
            ok(await upload(user.B, target, fill("n")));
            assert.equal(await state(target), "Valid");
            await removeTwice(target);
            ok(await remove(user.B, target));
            ok(await remove(user.A, target), target.absent);
            assert.equal(await state(target), "Gone");
        }
    });

    await drill("14. a leftover that both replicas' requests and the operator remove", async () => {
        const target = await uploaded(user.A, "attachment");
        await interrupted("cut-after", /^COMMIT/, () => remove(user.A, target));
        assert.equal(await state(target), "Unreferenced");
        const other = await uploaded(user.B, "attachment", target.parent);
        const answers = await Promise.all([remove(user.A, target), remove(user.B, target), removeTwice(target)]);
        for (const answer of answers.slice(0, 2)) ok(answer, 400);
        assert.deepEqual(await states([target, other]), ["Gone", "Valid"]);
    });

    // A rotation that writes back what it read before would bring the row back without its file. Then a row that is gone
    // isn't proof that it stays so, and nothing here may remove a file on that ground. DB-05 is what keeps it gone, so this
    // fails without it, and is never skipped
    await drill("4. a Send and an item that are deleted during a key rotation", async () => {
        // Before the rotation has locked anything, so that the deletion is committed first, and at its first write
        const points = { "before its locks": /^BEGIN|(INSERT INTO|UPDATE) "(sends|ciphers)"/, "at its first write": /(INSERT INTO|UPDATE) "(sends|ciphers)"/ };
        const results = [];
        const expected = [];
        for (const [kind, isUploading, point] of KINDS.flatMap((kind) => [false, true].flatMap((isUploading) => Object.keys(points).map((point) => [kind, isUploading, point])))) {
            const own = await newAccount();
            const target = await (isUploading ? reserve[kind](own.A) : uploaded(own.A, kind));
            const write = isUploading && await held(own, target, fill("z"));
            const key = encrypted("under the new account key");
            const rotate = await rotation(own.B, kind === "send" ? { sends: [{ ...sendData, id: target.parent, key }] }
                : { ciphers: [{ id: target.parent, type: 2, name: encrypted("rotated"), secureNote: { type: 0 }, attachments2: { [target.file]: { fileName: FILE_NAME, key } } }] });
            const removal = () => kind === "send" ? remove(own.B, target) : own.B.call("DELETE", `/api/ciphers/${target.parent}`);
            const rows = () => sql(`SELECT count(*) FROM ${kind === "send" ? "sends" : "ciphers"} WHERE uuid = '${target.parent}'`);
            const name = `${kind}${isUploading ? " during its upload" : ""}, ${point}`;
            const fault = B.proxy.interrupt("hold", points[point]);
            let timer;
            let statuses;
            try {
                const rotated = rotate();
                await Promise.race([fault.held, rotated.then(({ status, body }) => assert.fail(`not held: ${status} ${JSON.stringify(body)}`))]);
                // The locks of the rotation make the deletion wait for it
                const deletion = removal();
                await Promise.race([deletion, new Promise((resolve) => (timer = setTimeout(resolve, 1000)))]);
                B.proxy.clear();
                statuses = (await Promise.all([rotated, deletion])).map(({ status }) => status);
            } finally {
                clearTimeout(timer);
                B.proxy.clear();
            }
            const left = await rows();
            const [found, bytes] = [await state(target), object(target)];
            const [rotated, deleted] = statuses;
            if (write) {
                write.release();
                const answer = await write.answer;
                // The confirmation for a Send revises the account, which a request from before the rotation can't do any more.
                // That isn't a proof that the Send is gone, so its file stays. The one for an attachment only reads
                if (deleted === 200) ok(answer, kind === "send" ? 404 : 400);
                else if (kind === "send") unavailable(answer, name);
                else ok(answer);
            }
            results.push(`${name}: ${await state(target)}, ${left} rows`);
            if (deleted === 200) {
                assert.ok([200, 409].includes(rotated), `${name}: ${rotated}`);
                expected.push(`${name}: Gone, 0 rows`);
                continue;
            }
            // The rotation was first, and has ended the session of the deletion. That is refused, and has touched neither the
            // row, which is as the rotation wrote it, nor the bytes
            assert.deepEqual([point, rotated, deleted], ["at its first write", 200, 409], name);
            assert.deepEqual([found, bytes], isUploading ? ["Reserved", undefined] : ["Valid", fill("o")], name);
            assert.equal(await sql(kind === "send" ? `SELECT akey FROM sends WHERE uuid = '${target.parent}'`
                : `SELECT akey FROM attachments WHERE id = '${target.file}'`), key, name);
            assert.deepEqual(object(target), fill(isUploading ? "z" : "o"), name);
            assert.deepEqual(deletesOf(target), [], name);
            expected.push(`${name}: Valid, 1 rows`);
            await own.B.login();
            ok(await removal());
            assert.deepEqual([await state(target), await rows()], ["Gone", "0"], name);
        }
        lab.event("deleted-during-rotation", { results });
        assert.deepEqual(results, expected);
    });

    await startup;
});
