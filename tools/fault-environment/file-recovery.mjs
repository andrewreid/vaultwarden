// FIL-03: uploads and deletions that are interrupted on one of two managed replicas, and what the other makes of it.
// See docs/ha/FIL-03-upload-delete-recovery.md. Run with `tools/fault-environment/run.sh file-recovery`.
//
// Each replica has a proxy of its own to the database, which interrupts it at a chosen statement. The S3 stub does the same
// for a request to the storage.
import assert from "node:assert/strict";
import { createHash, generateKeyPairSync } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { PASSWORD_HASH, Recorder, Server, encrypted, signUp } from "../standalone-baseline/lib.mjs";
import { PostgresProxy } from "../standalone-baseline/pg-proxy.mjs";
import { Lab } from "./lab.mjs";
import { s3Stub } from "./stubs.mjs";

const S3 = process.env.VW_FAULT_STORAGE === "s3";
const DEPLOYMENT = "file-recovery";
const KEY = encrypted("file key");
const FILE_NAME = encrypted("file name");
const SMALL = 1024;
const TOO_LARGE = 2 * 1024 * 1024;
// What is left of a Send that is deleted while a key rotation saves its copy of it. DB-05 makes this "Gone"
const AFTER_ROTATION = "Absent";
const fill = (letter, size = SMALL) => Buffer.alloc(size, letter);
const sha256 = (bytes) => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;

function ok(answer, status = 200) {
    assert.equal(answer.status, status, JSON.stringify(answer.body));
    return answer.body;
}

test("interrupted uploads and deletions on two managed replicas", { timeout: 300_000 }, async (t) => {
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
        login_ratelimit_max_burst: 1000, unauthenticated_ratelimit_max_burst: 1000, log_level: "info",
    });
    writeFileSync(join(root, "release.json"), release, { mode: 0o600 });

    const replicas = {};
    for (const site of ["A", "B"]) {
        const proxy = await PostgresProxy.start(lab.db.url(site, "recovery"));
        services.push(() => proxy.stop());
        const settings = {
            // What lib.mjs sets for a standalone server is policy here
            WEB_VAULT_ENABLED: undefined, DISABLE_ADMIN_TOKEN: undefined, LOGIN_RATELIMIT_MAX_BURST: undefined,
            UNAUTHENTICATED_RATELIMIT_MAX_BURST: undefined, LOG_LEVEL: undefined, DOMAIN: undefined,
            VW_HA_CONFIG_MODE: "managed", VW_HA_DEPLOYMENT_ID: DEPLOYMENT, VW_HA_SITE_ID: site.toLowerCase(),
            VW_HA_POLICY_REVISION: sha256(release), CONFIG_FILE: join(root, "release.json"),
            DATABASE_URL: proxy.url, DATABASE_TIMEOUT: "5", DATABASE_MAX_CONNS: "4",
        };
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
        if (!bytes) return "Absent";
        return bytes.length === Number(size) ? "Valid" : "Mismatch";
    }
    const states = (targets) => Promise.all(targets.map(state));

    const item = async (device) => (await device.ok("POST", "/api/ciphers",
        { type: 2, name: encrypted("item"), secureNote: { type: 0 } })).id;
    const attachmentTarget = (parent, file, url) => ({ kind: "attachment", parent, file, url: `/api${url}`, absent: 400,
        key: `attachments/${parent}/${file}`, path: `/api/ciphers/${parent}/attachment/${file}` });
    const attachmentData = { key: KEY, fileName: FILE_NAME, fileSize: SMALL };
    const sendData = { type: 1, authType: 2, key: KEY, name: encrypted("Send"), file: { fileName: FILE_NAME }, fileLength: SMALL,
        deletionDate: new Date(Date.now() + 7 * 24 * 3600 * 1000).toISOString(), disabled: false };
    const reserve = {
        async attachment(device, parent) {
            parent ??= await item(device);
            const { url, attachmentId } = await device.ok("POST", `/api/ciphers/${parent}/attachment/v2`, attachmentData);
            return attachmentTarget(parent, attachmentId, url);
        },
        async send(device) {
            const { url, sendResponse: { id: parent, file: { id: file } } } = await device.ok("POST", "/api/sends/file/v2", sendData);
            return { kind: "send", parent, file, url: `/api${url}`, absent: 404, key: `sends/${parent}/${file}`, path: `/api/sends/${parent}` };
        },
    };
    const upload = (device, target, content) => device.upload(target.url, FILE_NAME, content);
    const remove = (device, target) => device.call("DELETE", target.path);
    async function uploaded(device, kind, parent) {
        const target = await reserve[kind](device, parent);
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
    async function interrupted(mode, statement, action, options) {
        const fault = A.proxy.interrupt(mode, statement, options);
        try {
            const answer = await action();
            assert.ok(fault.fired, `${statement} was interrupted`);
            return answer;
        } finally {
            A.proxy.clear();
        }
    }
    const drill = (name, options, run = options) => t.test(name, { timeout: 60_000, ...(run !== options && options) }, run);
    const s3Only = { skip: !S3 && "needs the S3 stub to hold a request" };

    await drill("a reservation whose commit is lost", async () => {
        const parent = await item(user.A);
        for (const [kind, method, path, body, rows] of [
            ["attachment", "POST", `/api/ciphers/${parent}/attachment/v2`, attachmentData, `SELECT id FROM attachments WHERE cipher_uuid = '${parent}'`],
            ["send", "POST", "/api/sends/file/v2", sendData, "SELECT uuid FROM sends"],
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

    await drill("the size correction whose commit is lost", async () => {
        for (const mode of ["cut", "cut-after"]) {
            const target = await reserve.attachment(user.A);
            const larger = fill("s", SMALL + 1);
            const answer = await interrupted(mode, /^COMMIT/, () => upload(user.A, target, larger));
            assert.ok(answer.status >= 400);
            assert.equal(await state(target), "Absent", "nothing was written");
            ok(await upload(user.B, target, larger));
            assert.equal(await state(target), "Valid");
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
        async "attachment of a wrong size"() {
            const target = await uploaded(user.A, "attachment");
            return { targets: [target], status: 400, remove: (site) => upload(user[site], target, fill("w", TOO_LARGE)) };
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

    await drill("each deletion whose commit is lost", async () => {
        for (const [name, prepare] of Object.entries(deletions)) {
            for (const mode of ["cut", "cut-after"]) {
                const { targets, remove, status = 200, cascade, repeats } = await prepare();
                const answer = await interrupted(mode, /^COMMIT/, () => remove("A"));
                assert.ok(answer.status >= 400, `${name}, ${mode}`);
                const after = await states(targets);
                lab.event("deletion-interrupted", { name, mode, status: answer.status, states: after });
                if (mode === "cut") {
                    only(after, ["Valid"]);
                    ok(await remove("B"), status);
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

    await drill("each deletion killed before its bytes and after them", s3Only, async () => {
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

    // The row comes back without its file, which is why a row that is gone isn't proof that it stays so
    await drill("a Send that is deleted during a key rotation", async () => {
        const own = await newAccount();
        const target = await uploaded(own.A, "send");
        const { profile } = await own.A.ok("GET", "/api/sync?excludeDomains=true");
        const { email } = own.A.account;
        const rotated = encrypted("Send key under the new account key");
        const fault = A.proxy.interrupt("hold", /INSERT INTO "sends"/);
        let timer;
        try {
            const rotation = own.A.call("POST", "/api/accounts/key-management/rotate-user-account-keys", {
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
                accountData: { folders: [], ciphers: [], sends: [{ ...sendData, id: target.parent, key: rotated }] },
            });
            await Promise.race([fault.held, rotation.then(({ status, body }) => assert.fail(`not held: ${status} ${JSON.stringify(body)}`))]);
            // A rotation that locks the account makes the deletion wait for it
            const deletion = remove(own.B, target);
            await Promise.race([deletion, new Promise((resolve) => (timer = setTimeout(resolve, 2000)))]);
            A.proxy.clear();
            ok(await rotation);
            ok(await deletion);
        } finally {
            clearTimeout(timer);
            A.proxy.clear();
        }
        const after = await state(target);
        lab.event("send-deleted-during-rotation", { state: after });
        assert.equal(after, AFTER_ROTATION);
    });

    await drill("a leftover that both replicas' requests and the operator remove", s3Only, async () => {
        const target = await uploaded(user.A, "attachment");
        await interrupted("cut-after", /^COMMIT/, () => remove(user.A, target));
        assert.equal(await state(target), "Unreferenced");
        const other = await uploaded(user.B, "attachment", target.parent);
        const answers = await Promise.all([1, 2].map(() => store.store.request("DELETE", target.key)));
        assert.deepEqual(answers.map(({ status }) => status), [204, 204]);
        assert.deepEqual(await states([target, other]), ["Gone", "Valid"]);
    });

    await drill("an item that is shared while its attachment is stored", s3Only, async () => {
        const { id: organizationId, collection } = await organization(user.A);
        const target = await reserve.attachment(user.A);
        const gate = store.hold("PUT", target.key);
        const pending = upload(user.A, target, fill("t"));
        await gate.arrived();
        const wrapped = encrypted("file key under the organization key");
        ok(await user.B.call("PUT", `/api/ciphers/${target.parent}/share`, { collectionIds: [collection],
            cipher: { id: target.parent, type: 2, name: encrypted("shared"), secureNote: { type: 0 }, organizationId,
                attachments2: { [target.file]: { fileName: FILE_NAME, key: wrapped } } } }));
        gate.release();
        ok(await pending);
        assert.equal(await state(target), "Valid");
        const attachment = await user.B.ok("GET", target.path);
        assert.equal(attachment.key, wrapped, "the upload doesn't bring the earlier key back");
    });
});
