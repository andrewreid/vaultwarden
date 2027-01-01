// FIL-02: the file operations of FIL-01 with the work split over two replicas, on each kind of storage.
// See docs/ha/FIL-02-shared-storage.md. Run with `tools/fault-environment/run.sh shared-storage`.
import assert from "node:assert/strict";
import { randomUUID, sign } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { request as httpRequest } from "node:http";
import { basename, dirname, isAbsolute, join, relative, sep } from "node:path";
import { test } from "node:test";
import { PASSWORD_HASH, Recorder, encrypted, until } from "../standalone-baseline/lib.mjs";
import { Lab } from "./lab.mjs";
import { ReconciliationFailure, reconcile } from "./ledger.mjs";
import { sha256, signedLifetime } from "./object-store.mjs";
import { qualify } from "./qualify-object-store.mjs";

const MIB = 1024 * 1024;
const FILE_NAME = encrypted("file name");
const KEY = encrypted("file key");
const PAIRS = [["A", "B"], ["B", "A"]];
const present = "acknowledged-and-present";
const superseded = "acknowledged-superseded";
const gone = "acknowledged-delete-absent";
const lost = "acknowledged-and-LOST";
const partial = "partial-effect";
// Whether a path leads out of a folder. A name such as `..tmp` inside of it doesn't.
function isOutside(root, path) {
    const way = relative(root, path);
    return way === ".." || way.startsWith(`..${sep}`) || isAbsolute(way);
}
const pause = (ms) => new Promise((done) => setTimeout(done, ms));
const literal = (value) => `'${value.replaceAll("'", "''")}'`;
const attachmentPath = (cipher, file = "") => `/api/ciphers/${cipher}/attachment${file && `/${file}`}`;
const attachmentKey = ({ parent, file }) => `attachments/${parent}/${file}`;
const sendKey = ({ parent, file }) => `sends/${parent}/${file}`;

function ok(answer, status = 200) {
    assert.equal(answer.status, status, JSON.stringify(answer.body));
    return answer.body;
}

function multipart(content, fields = {}) {
    const form = new FormData();
    for (const [name, value] of Object.entries(fields)) form.append(name, value);
    form.append("data", new Blob([content]), FILE_NAME);
    return { multipart: form };
}

// Registration and login through a chosen replica, each recorded as the row it has to leave.
class Enrollment extends Recorder {
    constructor(lab, replica, ledger) {
        super(lab.server(replica));
        Object.assign(this, { lab, replica, ledger });
    }

    call(_actor, method, path, options) {
        const where = path.endsWith("/register/finish") ? ["users", `email = ${literal(options.json.email)}`]
            : ["devices", `uuid = ${literal(options.form?.deviceIdentifier ?? "")}`];
        return this.lab.call(this.replica, method, path, options,
            { ledger: this.ledger, effect: { kind: "rows", rows: [where] } });
    }
}

test("shared storage across two replicas", { timeout: 600_000 }, async (t) => {
    const lab = new Lab();
    let cleanedUp = false;
    process.once("exit", (code) => {
        if (code !== 0 || !cleanedUp) process.stderr.write(`Fault evidence retained at ${lab.evidence}\n`);
        else if (!lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
    });
    const signals = { SIGTERM: 143, SIGINT: 130 };
    const interrupt = (signal) => void lab.close().finally(() => process.exit(signals[signal]));
    for (const signal of Object.keys(signals)) process.once(signal, interrupt);
    t.after(async () => {
        await lab.close();
        cleanedUp = true;
        for (const signal of Object.keys(signals)) process.off(signal, interrupt);
    });
    if (lab.keepEvidence) t.diagnostic(`Evidence in ${lab.evidence}`);
    await lab.start();

    const s3 = lab.s3;
    const drill = (name, options, run = options) => t.test(name, { timeout: 60_000, ...(run !== options && options) }, run);
    // Needs to stop a replica halfway through a write to a file, or to hold a request at the store.
    const localOnly = { skip: s3 && "local files only" };
    const s3Only = { skip: !s3 && "S3 only" };
    const stubOnly = { skip: !(s3 && !s3.real) && "the S3 stub only" };
    const realOnly = { skip: !s3?.real && "a real S3 server only", timeout: 400_000 };

    // What is stored, seen from outside the replicas. For S3 that is what the store answers to a client of its own.
    const path = (key) => join(lab.files.A, key);
    const stored = async (key) => s3 ? s3.store.get(key) : existsSync(path(key)) ? readFileSync(path(key)) : undefined;
    const seed = async (key, bytes) => {
        if (s3) return s3.store.put(key, bytes);
        mkdirSync(dirname(path(key)), { recursive: true });
        writeFileSync(path(key), bytes);
    };
    const unstore = async (key) => s3 ? s3.store.delete(key) : rmSync(path(key));
    const keys = async (folder) => s3 ? s3.store.list(folder) : existsSync(path(folder)) ? readdirSync(path(folder)) : [];
    const holds = async (key, bytes, message) => {
        const found = await stored(key);
        assert.ok(bytes === undefined ? found === undefined : found?.equals(Buffer.from(bytes)),
            `${message}: ${key} has ${found ? `${found.length} bytes, sha256 ${sha256(found)}` : "no bytes"}`);
    };
    const count = async (rows) => (await lab.db.sql(
        `SELECT ${rows.map(([table, where]) => `(SELECT count(*) FROM ${table} WHERE ${where})`).join(", ")}`)).split("|").map(Number);

    const setup = lab.ledger("setup");
    async function signUp(name, replica) {
        const recorder = new Enrollment(lab, replica, setup);
        const device = recorder.device(recorder.account(name), name);
        ok(await device.register().then(() => device.login()));
        return device;
    }
    const owner = await signUp("shared-owner", "A");
    const inOneWeek = new Date(Date.now() + 7 * 24 * 3600 * 1000).toISOString();

    const read = (replica, url, options) => lab.call(replica, "GET", url, { token: owner.token, ...options });
    const mutate = (ledger, replica, effect, method, url, options, witness) =>
        lab.call(replica, method, url, { token: owner.token, ...options }, { ledger, effect, witness });
    // Issuing a recipient token leaves nothing behind, so there is nothing for the ledger to compare.
    const recipientToken = async (replica, { parent }) => new Recorder(lab.server(replica)).call("recipient", "POST",
        "/identity/connect/token", { form: { grant_type: "send_access", client_id: "send", scope: "api.send.access",
            send_id: Buffer.from(parent.replaceAll("-", ""), "hex").toString("base64url") } });
    async function grant(replica, target) {
        if (target.type === "attachment") return read(replica, attachmentPath(target.parent, target.file), { token: target.token ?? owner.token });
        const token = await recipientToken(replica, target);
        if (token.status !== 200) return token;
        // Counts as one access. The counter has a drill of its own.
        return new Recorder(lab.server(replica)).call("recipient", "POST", `/api/sends/access/file/${target.file}`,
            { token: token.body.access_token });
    }
    // A client follows the link as it is. Only a link to the shared origin is sent to the replica under test.
    function follow(replica, link) {
        const url = new URL(link);
        assert.equal(url.origin, s3 ? s3.endpoint : lab.server("A").url, "the link points to the storage or to the shared origin");
        return fetch(s3 ? url : lab.server(replica).url + url.pathname + url.search,
            { redirect: "manual", signal: AbortSignal.timeout(30_000) });
    }
    async function download(replica, link) {
        const response = await follow(replica, link);
        return { status: response.status, bytes: Buffer.from(await response.arrayBuffer()) };
    }

    // Links to a stored file from both replicas, each of which works
    async function workingLinks(target, content) {
        const links = [];
        for (const issuer of ["A", "B"]) links.push(ok(await grant(issuer, target)).url);
        for (const link of links) {
            for (const replica of ["A", "B"]) {
                const { status, bytes } = await download(replica, link);
                assert.ok(status === 200 && bytes.equals(Buffer.from(content)), "the link works before the deletion");
            }
        }
        return links;
    }
    // Neither a new link, nor one from before the deletion, nor the storage gives the bytes of a deleted file.
    async function assertGone(target, links) {
        for (const replica of ["A", "B"]) {
            for (const link of links) assert.equal((await download(replica, link)).status, 404, `an old link to ${target.key} finds nothing through ${replica}`);
            assert.ok([400, 401, 404].includes((await grant(replica, target)).status), `no new link to ${target.key} through ${replica}`);
        }
        await holds(target.key, undefined, "after the deletion");
        assert.deepEqual(await keys(dirname(target.key) + "/"), [], "nothing is listed after the deletion");
    }

    async function probe(effect, _witness, replica) {
        if (effect.kind === "rows") {
            const found = [...await count(effect.rows), ...await Promise.all([
                ...(effect.folders ?? []).map(async (folder) => (await keys(folder)).length),
                ...(effect.files ?? []).map(async (key) => await stored(key) ? 1 : 0)])];
            return found.every((n) => n > 0) ? "present" : found.some((n) => n > 0) ? "partial" : "absent";
        }
        assert.equal(effect.kind, "bytes");
        const granted = await grant(replica, effect);
        if (granted.status !== 200) {
            assert.ok([400, 404].includes(granted.status), `unexpected grant status ${granted.status}`);
            return await stored(effect.key) ? "partial" : "absent";
        }
        const { status, bytes } = await download(replica, granted.body.url);
        if (status === 404) return "absent";
        assert.equal(status, 200, "unexpected download status");
        const size = effect.type === "send" || Number(granted.body.size) === bytes.length;
        return size && effect.sha256.includes(sha256(bytes)) ? "present" : "partial";
    }

    const completed = [];
    const classify = ({ results }) => results.map(({ classification }) => classification);
    async function verify({ name, ledger, expected, contents = [] }, stage, replicas = ["A", "B"]) {
        for (const replica of replicas) {
            const report = await reconcile(ledger.path, (effect, witness) => probe(effect, witness, replica));
            lab.event("reconciled", { name, stage, replica, ...report });
            assert.deepEqual(classify(report), expected, `${name} through ${replica}`);
            for (const [target, bytes] of contents) {
                const found = await download(replica, ok(await grant(replica, target)).url);
                assert.ok(found.status === 200 && found.bytes.equals(bytes), `${name} has the bytes of the winner through ${replica}, ${stage}`);
            }
        }
    }
    // `contents` are the exact bytes of files whose ledger allows more than one outcome, as of uploads that race.
    async function record(name, ledger, expected, contents) {
        lab.seal(ledger);
        const scenario = { name, ledger, expected, contents };
        await verify(scenario, "recorded");
        completed.push(scenario);
    }
    async function failsReconciliation(event, details, ledger, expected, replica = "B") {
        await assert.rejects(() => reconcile(ledger.path, (effect, witness) => probe(effect, witness, replica)), (error) => {
            assert.ok(error instanceof ReconciliationFailure, `${details.name}: ${error.message}`);
            assert.deepEqual(classify(error.report), expected, details.name);
            lab.event(event, { ...details, replica, ...error.report });
            return true;
        });
    }
    const control = (name, ...args) => failsReconciliation("negative-control-detected", { name }, ...args);
    // Behavior of today that loses or mixes acknowledged work. The package that fixes it has to change the expectation.
    // The ledger shows that something is wrong. What exactly is stored is asserted next to each.
    const hazard = (id, owner, ledger, expected, replica) => {
        lab.seal(ledger);
        return failsReconciliation("hazard-observed", { name: id, owner }, ledger, expected, replica);
    };

    const bytesEffect = (target, ...contents) => ({ kind: "bytes", ...target, sha256: contents.map(sha256) });
    async function createCipher(replica, organization) {
        const id = randomUUID();
        const cipher = { type: 2, name: encrypted(id), favorite: false, secureNote: { type: 0 } };
        const body = organization ? { cipher: { ...cipher, organizationId: organization.id }, collectionIds: organization.collections } : cipher;
        const effect = { kind: "rows", rows: [["ciphers", `name = ${literal(encrypted(id))}`]] };
        return ok(await mutate(setup, replica, effect, "POST", organization ? "/api/ciphers/create" : "/api/ciphers", { json: body })).id;
    }
    async function reserveAttachment(ledger, replica, size, cipher) {
        const parent = cipher ?? await createCipher(replica);
        const effect = { kind: "rows", object: parent, rows: [["attachments", `cipher_uuid = ${literal(parent)}`]] };
        const { attachmentId, url } = ok(await mutate(ledger, replica, effect, "POST", attachmentPath(parent, "v2"),
            { json: { key: KEY, fileName: FILE_NAME, fileSize: size } }));
        const target = { type: "attachment", object: parent, parent, file: attachmentId, url: `/api${url}` };
        return { ...target, key: attachmentKey(target) };
    }
    async function reserveSend(ledger, replica, size, extra) {
        const name = encrypted(randomUUID());
        const effect = { kind: "rows", object: name, rows: [["sends", `name = ${literal(name)}`]] };
        const { sendResponse, url } = ok(await mutate(ledger, replica, effect, "POST", "/api/sends/file/v2", { json: {
            type: 1, authType: 2, key: KEY, name, file: { fileName: FILE_NAME }, fileLength: size, deletionDate: inOneWeek, disabled: false, ...extra,
        } }));
        const target = { type: "send", object: name, parent: sendResponse.id, file: sendResponse.file.id, url: `/api${url}` };
        return { ...target, key: sendKey(target) };
    }
    const reserve = { attachment: reserveAttachment, send: reserveSend };
    const upload = (ledger, replica, target, content, effect = bytesEffect(target, content)) =>
        mutate(ledger, replica, effect, "POST", target.url, multipart(content));
    const removal = ({ type, object, parent, file, key }) => ({ kind: "rows", object, deleted: true,
        rows: [type === "send" ? ["sends", `uuid = ${literal(parent)}`] : ["attachments", `id = ${literal(file)}`]], files: [key] });
    const remove = (ledger, replica, target, effect = removal(target)) => mutate(ledger, replica, effect, "DELETE",
        target.type === "send" ? `/api/sends/${target.parent}` : attachmentPath(target.parent, target.file));
    const rowsOf = async (target) => (await count([removal(target).rows[0]]))[0];
    // Operations that race are separate histories: the ledger orders only what was issued one after the other.
    const racing = (effect) => ({ ...effect, object: undefined });

    // A session that holds a lock until it is released, so that both replicas wait at the same statement.
    async function whileLocked(statement, action) {
        const session = lab.db.sql(`BEGIN; ${statement}; SELECT pg_sleep(30);`, { application: "fault-lock", timeout: 35_000 }).catch(() => {});
        await until("the lock is held", async () => await lab.db.sql(
            "SELECT 1 FROM pg_stat_activity WHERE application_name = 'fault-lock' AND wait_event = 'PgSleep'") === "1");
        try {
            return await action((expected) => until(`${expected} wait for the lock`, async () => await lab.db.sql(
                `SELECT string_agg(n, ' ' ORDER BY n) FROM (SELECT application_name || ':' || count(*) AS n FROM pg_stat_activity
                 WHERE application_name IN ('vw-A','vw-B') AND wait_event_type = 'Lock' GROUP BY application_name) waiting`) === expected, 5_000));
        } finally {
            await lab.db.sql("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE application_name = 'fault-lock'");
            await session;
        }
    }

    // Starts an upload through A and stops A while the file at its final path is still incomplete. The signal can come after
    // the last byte. That says nothing about the product, so such an attempt has to succeed and is repeated with a new file.
    async function stopMidWrite(name, prepare) {
        for (let attempt = 1; attempt <= 5; attempt++) {
            const ledger = lab.ledger(attempt === 1 ? name : `${name}-attempt-${attempt}`);
            const { target, start } = await prepare(ledger);
            const pending = start();
            const size = () => statSync(path(target.key), { throwIfNoEntry: false })?.size ?? 0;
            const deadline = Date.now() + 15_000;
            while (size() === 0) {
                assert.ok(Date.now() < deadline, "the write starts");
                await new Promise(setImmediate);
            }
            await lab.replicaFault("A", "pause");
            const written = size();
            if (written < LARGE) return { ledger, target, pending, written };
            await lab.replicaFault("A", "resume");
            ok(await pending);
            assert.equal((await stored(target.key)).length, LARGE, "an upload that wasn't interrupted is complete");
            lab.event("injection-missed", { name, attempt });
        }
        assert.fail(`INCONCLUSIVE: ${name} could not stop A during its write in 5 attempts`);
    }
    // Takes long enough to write to be stopped halfway, and is more than the socket buffers of a download hold
    const LARGE = 24 * MIB;
    const large = (letter) => Buffer.alloc(LARGE, letter);
    // Where a replica buffers its uploads, with links resolved
    const scratchFolder = (replica) => realpathSync(lab.settings(replica).TMP_FOLDER);
    const scratch = (replica) => readdirSync(scratchFolder(replica));

    // Sends the first half of an upload. `finish` sends the rest and waits for the answer.
    async function beginUpload(replica, target, content) {
        const form = new Response(multipart(content).multipart);
        const body = Buffer.from(await form.arrayBuffer());
        const url = new URL(lab.server(replica).url + target.url);
        const request = httpRequest(url, { method: "POST", headers: { Authorization: `Bearer ${owner.token}`,
            "Content-Type": form.headers.get("content-type"), "Content-Length": body.length } });
        const answer = new Promise((resolve) => {
            request.on("response", (response) => {
                response.resume();
                response.on("end", () => resolve({ status: response.statusCode }));
            });
            request.on("error", () => resolve({ status: undefined }));
        });
        request.write(body.subarray(0, body.length / 2));
        return { answer, finish: () => (request.end(body.subarray(body.length / 2)), answer) };
    }

    // Links that name the server itself, without the fault proxy in between, until the server refuses them. This runs next to
    // the other drills, as it only reads from the server.
    let expiry;
    await drill("links that name the real server itself", realOnly, async () => {
        await lab.replicaFault("B", "restart", { ATTACHMENTS_FOLDER: s3.folder("attachments", { direct: true }), SENDS_FOLDER: s3.folder("sends", { direct: true }) });
        const links = [];
        for (const [type, seconds] of [["attachment", 60], ["send", 300]]) {
            const target = await reserve[type](setup, "A", 6 * MIB);
            const content = Buffer.alloc(6 * MIB, "d");
            s3.store.created.keys.add(target.key); // B stores it past the proxy, which notes the others
            ok(await upload(setup, "B", target, content));
            const { url } = ok(await grant("B", target));
            assert.equal(new URL(url).origin, s3.store.endpoint, "the link names the server");
            const response = await fetch(url);
            assert.ok(response.status === 200 && Buffer.from(await response.arrayBuffer()).equals(content));
            assert.equal(signedLifetime(url).seconds, seconds);
            links.push({ type, seconds, url });
        }
        await lab.replicaFault("B", "restart");
        expiry = Promise.all(links.map(async ({ type, seconds, url }) => {
            const { signedAt, expiresAt } = signedLifetime(url);
            const probe = async () => {
                const at = (Date.now() - signedAt) / 1000;
                const response = await fetch(url, { headers: { Range: "bytes=0-0" } });
                const code = /<Code>(\w+)</.exec(await response.text())?.[1];
                return { at, status: response.status, code };
            };
            await pause(expiresAt - 3_000 - Date.now());
            let last;
            let next = await probe();
            while ([200, 206].includes(next.status)) {
                assert.ok(next.at < seconds + 10, `a link of ${seconds} seconds still works after ${next.at}`);
                last = next;
                await pause(200);
                next = await probe();
            }
            return { type, seconds, last, denied: next };
        }));
        expiry.catch(() => {});
    });

    await drill("standard paths, local scratch space and the S3 feature", async () => {
        const roots = [...new Set([lab.data, lab.files.A, lab.files.B].map((folder) => realpathSync(folder)))];
        const folders = ["A", "B"].map(scratchFolder);
        for (const root of roots) {
            for (const folder of folders) assert.ok(isOutside(root, folder), `the scratch folder ${folder} is outside the shared ${root}`);
            for (const name of ["", "tmp", "..tmp-A", "../" + basename(root)]) assert.ok(!isOutside(root, join(root, name)), `negative control: ${name || "the root"} is shared`);
        }
        assert.notEqual(folders[0], folders[1], "each replica has its own");
        if (lab.mounted) {
            const device = (folder) => statSync(folder).dev;
            const mounts = [lab.files.A, lab.files.B].map(device);
            assert.notEqual(mounts[0], mounts[1], "VW_FAULT_FILES_A and _B are two mounts, each with its own cache");
            for (const folder of folders) assert.ok(!mounts.includes(device(folder)), `${folder} is on another file system than the shared files`);
        }

        const ledger = lab.ledger("scratch");
        const content = Buffer.alloc(2 * MIB, "s");
        const target = await reserveAttachment(ledger, "A", content.length);
        const transfer = await beginUpload("B", target, content);
        await until("B buffers the request in its own scratch folder", () => scratch("B").length === 1);
        assert.deepEqual(scratch("A"), [], "A has no part in it");
        await holds(target.key, undefined, "an incomplete request isn't in the storage");
        ok(await transfer.finish());
        await until("the scratch file is removed", () => scratch("B").length === 0);
        await holds(target.key, content, "after the upload");
        if (s3) {
            assert.ok(!existsSync(join(lab.data, "attachments")) && !existsSync(join(lab.data, "sends")), "nothing falls back to the disk");
        } else if (lab.files.A === lab.data) {
            assert.deepEqual(readFileSync(join(lab.data, "attachments", target.parent, target.file)), content, "DATA_FOLDER/attachments/<cipher>/<file>");
            const send = await reserveSend(setup, "A", 1);
            ok(await upload(setup, "B", send, "x"));
            assert.equal(readFileSync(join(lab.data, "sends", send.parent, send.file), "utf8"), "x", "DATA_FOLDER/sends/<send>/<file>");
        }
        lab.event("scratch-local", { uploadedThrough: "B", otherReplicaScratch: 0, separateFileSystem: Boolean(lab.mounted) });
        // The transfer bypassed the ledger to control its timing. The same upload again records it.
        ok(await upload(ledger, "A", target, content));
        await record("scratch", ledger, [superseded, present]);
    });

    for (const [first, second] of PAIRS) {
        await drill(`reserve on ${first}, upload on ${second}, read on both, delete on ${first}`, async () => {
            for (const type of ["attachment", "send"]) {
                // 6 MiB makes OpenDAL use a multipart upload
                for (const size of [1024, 6 * MIB]) {
                    const name = `${type}-${first}${second}-${size}`;
                    const ledger = lab.ledger(name);
                    const content = Buffer.alloc(size, `${type}${first}`);
                    const target = await reserve[type](ledger, first, size);
                    const early = ok(await grant(second, target));
                    for (const replica of [first, second]) assert.equal((await download(replica, early.url)).status, 404, "a grant can precede the bytes");
                    ok(await upload(ledger, second, target, content));
                    for (const issuer of [first, second]) {
                        const { url } = ok(await grant(issuer, target));
                        for (const reader of [first, second]) {
                            const { status, bytes } = await download(reader, url);
                            assert.equal(status, 200);
                            assert.ok(bytes.equals(content), `granted by ${issuer}, read through ${reader}`);
                        }
                    }
                    assert.ok((await download(first, early.url)).bytes.equals(content), "the early grant reads the later bytes");
                    if (type === "send") {
                        assert.match(ok(await upload(ledger, first, target, content, { ...bytesEffect(target, content), expectedRejection: true }), 400).message,
                            /already been uploaded/);
                    }
                    const again = type === "send" ? ["rejected-but-present"] : [];
                    if (size > 1024) {
                        await record(name, ledger, [superseded, present, ...again]);
                        continue;
                    }
                    ok(await remove(ledger, first, target));
                    await assertGone(target, [early.url]);
                    await record(name, ledger,
                        [superseded, superseded, ...again.map(() => "rejected-superseded"), gone]);
                }
            }
        });
    }

    await drill("size mismatch, legacy upload, limits and validity seen by the other replica", async () => {
        const ledger = lab.ledger("semantics");
        const attachment = await reserveAttachment(setup, "A", 2 * MIB);
        ok(await mutate(ledger, "B", racing(removal(attachment)), "POST", attachment.url, multipart("short")), 400);
        const wrong = await reserveSend(setup, "A", 10);
        ok(await mutate(ledger, "B", racing(removal(wrong)), "POST", wrong.url, multipart("short")), 400);
        // Rejected, and it did what it says: the reservation is gone for both replicas.
        for (const target of [attachment, wrong]) await assertGone(target, []);

        const parent = await createCipher("A");
        const content = "legacy bytes";
        const effect = { kind: "rows", object: parent, rows: [["attachments", `cipher_uuid = ${literal(parent)}`]], folders: [`attachments/${parent}/`] };
        const { attachments: [{ id: file }] } = ok(await mutate(ledger, "B", effect, "POST", attachmentPath(parent), multipart(content, { key: KEY })));
        for (const replica of ["A", "B"]) {
            const { url } = ok(await grant(replica, { type: "attachment", parent, file }));
            assert.equal((await download(replica, url)).bytes.toString(), content);
        }

        const limited = await reserveSend(ledger, "A", 1, { maxAccessCount: 2 });
        const target = { ...limited, object: undefined };
        ok(await upload(setup, "B", target, "x"));
        const links = [ok(await grant("A", target)).url, ok(await grant("B", target)).url];
        for (const replica of ["A", "B"]) assert.equal((await grant(replica, target)).status, 404, "one counter for both replicas");
        const disabled = await reserveSend(ledger, "B", 1);
        ok(await upload(setup, "A", { ...disabled, object: undefined }, "y"));
        const before = ok(await grant("B", disabled)).url;
        ok(await mutate(ledger, "A", { kind: "rows", rows: [["sends", `uuid = ${literal(disabled.parent)} AND disabled`]] },
            "PUT", `/api/sends/${disabled.parent}`, { json: { type: 1, authType: 2, key: KEY, name: disabled.object, file: null, deletionDate: inOneWeek, disabled: true } }));
        assert.equal((await grant("B", disabled)).status, 404, "B refuses what A disabled");
        for (const link of [...links, before]) assert.equal((await download("B", link)).status, 200, "issued grants stay usable");
        // The mismatches are deletions that the API reports as an error.
        lab.seal(ledger);
        const report = await reconcile(ledger.path, (effect, witness) => probe(effect, witness, "B")).catch((error) => error.report);
        assert.deepEqual(report.results.map(({ classification }) => classification),
            ["rejected-but-present", "rejected-but-present", present, present, present, present]);
    });

    await drill("cascades on B remove the rows and bytes written through A", async () => {
        const ledger = lab.ledger("cascades");
        const withFile = async (cipher) => {
            const target = await reserveAttachment(ledger, "A", 4, cipher);
            ok(await upload(ledger, "A", target, "file"));
            return target;
        };
        const cascade = (object, rows, ...targets) => ({ kind: "rows", object, deleted: true, files: targets.map(({ key }) => key),
            folders: targets.map(({ key }) => dirname(key) + "/"),
            rows: [...rows, ...targets.map(({ type, parent }) => type === "send" ? ["sends", `uuid = ${literal(parent)}`]
                : ["attachments", `cipher_uuid = ${literal(parent)}`])] });
        const hard = await withFile();
        const hardLinks = await workingLinks(hard, "file");
        ok(await mutate(ledger, "B", cascade(hard.parent, [["ciphers", `uuid = ${literal(hard.parent)}`]], hard), "DELETE", `/api/ciphers/${hard.parent}`));
        await assertGone(hard, hardLinks);

        const name = encrypted("organization");
        const org = ok(await mutate(setup, "A", { kind: "rows", rows: [["organizations", "name = 'Shared storage'"]] },
            "POST", "/api/organizations", { json: { name: "Shared storage", billingEmail: owner.account.email, collectionName: name, key: KEY,
                keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("org private key") }, planType: 0 } }));
        const { data: [collection] } = ok(await read("B", `/api/organizations/${org.id}/collections`));
        const shared = await withFile(await createCipher("A", { id: org.id, collections: [collection.id] }));
        const sharedLinks = await workingLinks(shared, "file");
        ok(await mutate(ledger, "B", cascade(shared.parent, [["ciphers", `uuid = ${literal(shared.parent)}`]], shared),
            "POST", `/api/ciphers/purge?organizationId=${org.id}`, { json: { masterPasswordHash: PASSWORD_HASH } }));
        await assertGone(shared, sharedLinks);
        await record("cascades", ledger, [superseded, superseded, gone, superseded, superseded, gone]);

        // An account whose files were written through A, deleted through B
        const accounts = lab.ledger("account-delete");
        const leaving = await signUp("leaving", "A");
        const as = { token: leaving.token };
        const sendName = encrypted(randomUUID());
        const created = ok(await mutate(setup, "A", { kind: "rows", rows: [["users", "true"]] }, "POST", "/api/sends/file/v2", { ...as, json: {
            type: 1, authType: 2, key: KEY, name: sendName, file: { fileName: FILE_NAME }, fileLength: 1, deletionDate: inOneWeek, disabled: false } }));
        const everyone = { kind: "rows", rows: [["users", "true"]] };
        ok(await mutate(setup, "A", everyone, "POST", `/api${created.url}`, { ...as, ...multipart("z") }));
        const cipher = ok(await mutate(setup, "A", everyone, "POST", "/api/ciphers",
            { ...as, json: { type: 2, name: encrypted("leaving"), favorite: false, secureNote: { type: 0 } } })).id;
        const { attachments: [{ id: file }] } = ok(await mutate(setup, "A", everyone, "POST", attachmentPath(cipher), { ...as, ...multipart("z", { key: KEY }) }));
        const files = [{ type: "send", parent: created.sendResponse.id, file: created.sendResponse.file.id }, { type: "attachment", parent: cipher, file, ...as }]
            .map((target) => ({ ...target, key: (target.type === "send" ? sendKey : attachmentKey)(target) }));
        const links = [];
        for (const target of files) links.push(await workingLinks(target, "z"));
        ok(await mutate(accounts, "B", { kind: "rows", deleted: true, files: files.map(({ key }) => key), folders: files.map(({ key }) => dirname(key) + "/"), rows: [["users", `email = ${literal(leaving.account.email)}`],
            ["sends", `uuid = ${literal(created.sendResponse.id)}`], ["attachments", `cipher_uuid = ${literal(cipher)}`]] },
        "DELETE", "/api/accounts", { ...as, json: { masterPasswordHash: PASSWORD_HASH } }));
        for (const [i, target] of files.entries()) await assertGone(target, links[i]);
        await record("account-delete", accounts, [gone]);
    });

    await drill("negative controls: lost, damaged and leftover bytes fail the comparison", async () => {
        for (const type of ["attachment", "send"]) {
            const ledger = lab.ledger(`control-${type}`);
            const target = await reserve[type](ledger, "A", 5);
            if (s3) lab.serviceFault("s3", "drop");
            try {
                ok(await upload(ledger, "B", target, "bytes"));
            } finally {
                if (s3) lab.serviceFault("s3", "ok");
                else await unstore(target.key);
            }
            lab.seal(ledger);
            await control(`${type}-acknowledged-without-bytes`, ledger, [superseded, lost]);
            await seed(target.key, "by");
            await control(`${type}-truncated`, ledger, [superseded, partial]);
            await seed(target.key, "other");
            await control(`${type}-wrong-bytes`, ledger, [superseded, partial]);
            await seed(target.key, "bytes");
            await verify({ name: `control-${type}`, ledger, expected: [superseded, present] }, "restored");

            const deletion = lab.ledger(`control-${type}-delete`);
            if (s3) lab.serviceFault("s3", "keep");
            try {
                ok(await remove(deletion, "A", target));
            } finally {
                if (s3) lab.serviceFault("s3", "ok");
                else await seed(target.key, "bytes");
            }
            lab.seal(deletion);
            await control(`${type}-bytes-kept-after-delete`, deletion, [lost]);
            await unstore(target.key);
            await verify({ name: `control-${type}-delete`, ledger: deletion, expected: [gone] }, "restored");
            // A deleted attachment whose row comes back has to fail too
            if (type === "attachment") {
                const values = [target.file, target.parent, FILE_NAME, KEY].map(literal);
                await lab.db.sql(`INSERT INTO attachments (id, cipher_uuid, file_name, akey, file_size) VALUES (${values}, 5)`);
                await control("attachment-row-kept-after-delete", deletion, [lost]);
                await lab.db.sql(`DELETE FROM attachments WHERE id = ${literal(target.file)}`);
            }
        }
    });

    await drill("simultaneous uploads of one file Send: exactly one is accepted", async () => {
        const ledger = lab.ledger("send-race");
        const contents = { A: Buffer.alloc(MIB, "a"), B: Buffer.alloc(MIB, "b") };
        const sends = await Promise.all([1, 2, 3].map(() => reserveSend(setup, "A", MIB)));
        // Both replicas pass their checks for an existing file at nearly the same moment.
        let attempts;
        await whileLocked("LOCK TABLE org_policies IN ACCESS EXCLUSIVE MODE", async (waiting) => {
            attempts = sends.flatMap((target) => ["A", "B"].map(async (replica) => ({ target, replica, answer: await upload(ledger, replica, target, contents[replica],
                { ...racing(bytesEffect(target, contents.A, contents.B)), expectedRejection: true }) })));
            await waiting("vw-A:3 vw-B:3");
        });
        const answers = await Promise.all(attempts);
        const contentsOf = [];
        for (const target of sends) {
            const pair = answers.filter((attempt) => attempt.target === target);
            assert.deepEqual(pair.map(({ answer }) => answer.status).sort(), [200, 400], "one upload wins");
            const winner = pair.find(({ answer }) => answer.status === 200).replica;
            await holds(target.key, contents[winner], "the accepted upload is the one that is stored");
            contentsOf.push([target, contents[winner]]);
        }
        await record("send-race", ledger, answers.sort((a, b) => a.answer.id - b.answer.id)
            .map(({ answer }) => answer.status === 200 ? present : "rejected-but-present"), contentsOf);
    });

    await drill("S3 conditional writes decide the race for a file Send", s3Only, async () => {
        for (const [size, operation] of [[1024, "PUT"], [6 * MIB, "COMPLETE"]]) {
            const ledger = lab.ledger(`send-condition-${operation}`);
            const contents = [Buffer.alloc(size, "a"), Buffer.alloc(size, "b")];
            const target = await reserveSend(setup, "A", size);
            const gate = s3.hold(operation, target.key);
            const late = upload(ledger, "A", target, contents[0], racing(bytesEffect(target, contents[0])));
            assert.equal((await gate.arrived()).condition, "*", `${operation} carries If-None-Match: *`);
            ok(await upload(ledger, "B", target, contents[1], racing(bytesEffect(target, contents[1]))));
            gate.release();
            ok(await late, 400);
            await holds(target.key, contents[1], "the accepted bytes were not replaced");
            // The bytes of A don't match, those of B do
            lab.seal(ledger);
            const { report } = await reconcile(ledger.path, (effect) => probe(effect, {}, "B")).catch((error) => error);
            assert.deepEqual(classify(report), [partial, present]);
        }
    });

    await drill("a file Send is deleted while a conditional write for it is on its way", s3Only, async () => {
        // AWS documents 409 for the write. Other stores let it in, as nothing is there anymore when it takes effect.
        for (const conflicts of s3.real ? [undefined] : [true, false]) {
            if (!s3.real) s3.conflicts = conflicts;
            for (const [size, operation] of [[1024, "PUT"], [6 * MIB, "COMPLETE"]]) {
                const name = `send-deleted-before-${operation}${s3.real ? "" : conflicts ? "-409" : "-200"}`;
                const ledger = lab.ledger(name);
                const [late, accepted] = ["a", "b"].map((letter) => Buffer.alloc(size, letter));
                const target = await reserveSend(setup, "A", size);
                const gate = s3.hold(operation, target.key);
                const writing = upload(setup, "A", { ...target, object: undefined }, late);
                await gate.arrived();
                ok(await upload(setup, "B", { ...target, object: undefined }, accepted));
                const links = await workingLinks(target, accepted);
                ok(await remove(ledger, "B", target));
                gate.release();
                const { status } = await writing;
                lab.event("conditional-write-after-delete", { operation, status, realStore: s3.real });
                if (!s3.real) assert.equal(status, conflicts ? 400 : 200);
                assert.equal(await rowsOf(target), 0, "the Send stays deleted");
                if (status === 200) {
                    await holds(target.key, late, "the late write is stored");
                    await hazard(`H2-orphan-after-delete-${operation}`, "FIL-03", ledger, [lost]);
                    await unstore(target.key);
                } else {
                    ok({ status }, 400);
                    await assertGone(target, links);
                    await record(name, ledger, [gone]);
                }
            }
        }
    });

    await drill("simultaneous uploads of one attachment", async () => {
        if (s3) {
            const ledger = lab.ledger("attachment-race");
            // Unconditional, but each write replaces the whole object
            const target = await reserveAttachment(setup, "A", 1024);
            const contents = [Buffer.alloc(1024, "a"), Buffer.alloc(1024, "b")];
            // The write of A is the last one by construction, so after both it has to be there, whoever was acknowledged.
            const effect = racing(bytesEffect(target, contents[0]));
            const gate = s3.hold("PUT", target.key);
            const late = upload(ledger, "A", target, contents[0], effect);
            assert.equal((await gate.arrived()).condition, undefined, "attachments have no condition");
            ok(await upload(ledger, "B", target, contents[1], effect));
            gate.release();
            ok(await late);
            await holds(target.key, contents[0], "the last write wins");
            return record("attachment-race", ledger, [present, present], [[target, contents[0]]]);
        }
        const effectOn = (target) => racing(bytesEffect(target, large("a"), large("b")));
        const { ledger, target, pending, written } = await stopMidWrite("attachment-race", async (ledger) => {
            const target = await reserveAttachment(setup, "A", LARGE);
            return { target, start: () => upload(ledger, "A", target, large("a"), effectOn(target)) };
        });
        try {
            ok(await upload(ledger, "B", target, large("b"), effectOn(target)));
        } finally {
            await lab.replicaFault("A", "resume");
        }
        ok(await pending);
        await holds(target.key, Buffer.concat([large("b").subarray(0, written), large("a").subarray(written)]), "B's start and A's end");
        await hazard("H1-spliced-attachment", "FIL-03", ledger, [partial, partial]);
    });

    await drill("deleting on one replica during a download from the other", async () => {
        for (const type of ["attachment", "send"]) {
            const ledger = lab.ledger(`delete-during-read-${type}`);
            const size = s3 ? 1024 : LARGE;
            const content = Buffer.alloc(size, "r");
            const target = await reserve[type](ledger, "A", size);
            ok(await upload(ledger, "A", target, content));
            const { url } = ok(await grant("B", target));
            if (s3) {
                // The client reads from the store, so the order of A's own steps decides what it gets.
                const gate = s3.hold("DELETE", target.key);
                const removing = remove(ledger, "A", target);
                await gate.arrived();
                assert.ok((await download("B", url)).bytes.equals(content), "an issued link works until the object is deleted");
                assert.equal((await grant("B", target)).status, type === "send" ? 200 : 400, "the row of an attachment is deleted first, that of a Send last");
                gate.release();
                ok(await removing);
            } else {
                const response = await follow("B", url);
                const reader = response.body.getReader();
                const chunks = [(await reader.read()).value];
                ok(await remove(ledger, "A", target));
                let broken;
                try {
                    for (let chunk; !(chunk = await reader.read()).done;) chunks.push(chunk.value);
                } catch (error) {
                    broken = error;
                }
                const intact = Buffer.concat(chunks).equals(content);
                lab.event("delete-during-read", { type, intact, aborted: Boolean(broken) });
                // A file that is deleted while it is open stays readable on a POSIX file system, not over NFS.
                if (lab.files.A === lab.data) assert.ok(intact, "the download that had started completes");
                else assert.ok(intact || broken, "a download that can't complete is cut off, which the client notices");
            }
            await assertGone(target, [url]);
            await record(`delete-during-read-${type}`, ledger, [superseded, superseded, gone]);
        }
    });

    await drill("deleting on B during an upload on A", async () => {
        for (const type of ["attachment", "send"]) {
            const name = `delete-during-upload-${type}`;
            const content = s3 ? Buffer.alloc(1024, "a") : large("a");
            const prepare = async (ledger) => {
                const target = await reserve[type](setup, "A", content.length);
                return { target, start: () => upload(ledger, "A", target, content, racing(bytesEffect(target, content))) };
            };
            const deletion = lab.ledger(`${name}-delete`);
            const removing = (target) => remove(deletion, "B", target, racing(removal(target)));
            if (s3) {
                const { target, start } = await prepare(lab.ledger(name));
                const gate = s3.hold("PUT", target.key);
                const pending = start();
                await gate.arrived();
                ok(await removing(target));
                gate.release();
                ok(await pending);
                assert.equal(await rowsOf(target), 0, "the row stays deleted");
                await holds(target.key, content, "acknowledged by A after B had deleted it");
                await hazard(`H2-orphan-after-delete-${type}`, "FIL-03", deletion, [lost]);
                await unstore(target.key);
            } else {
                const { target, pending } = await stopMidWrite(name, prepare);
                try {
                    ok(await removing(target));
                } finally {
                    await lab.replicaFault("A", "resume");
                }
                // A goes on writing to the file that B unlinked, so the deletion prevails.
                lab.event("upload-into-deleted-file", { type, status: (await pending).status });
                await assertGone(target, []);
                await record(`${name}-delete`, deletion, [gone]);
            }
        }

        // A has read the row of the reservation, then B deletes it, and A saves the corrected size: the row is back.
        const ledger = lab.ledger("row-returns");
        const target = await reserveAttachment(setup, "A", 100);
        const content = "size corrected";
        let deleting;
        let uploading;
        try {
            await whileLocked(`SELECT 1 FROM attachments WHERE id = ${literal(target.file)} FOR UPDATE`, async (waiting) => {
                deleting = remove(ledger, "B", target, racing(removal(target)));
                await waiting("vw-B:1");
                uploading = upload(ledger, "A", target, content, racing(bytesEffect(target, content)));
                await waiting("vw-A:1 vw-B:1");
                // B finishes its deletion, bytes included, before A goes on to store them
                await lab.replicaFault("A", "pause");
            });
            ok(await deleting);
        } finally {
            await lab.replicaFault("A", "resume");
        }
        ok(await uploading);
        assert.deepEqual(await count([["attachments", `id = ${literal(target.file)} AND file_size = ${content.length}`]]), [1], "the row is back, with the size of A");
        await holds(target.key, content, "the bytes are there as well");
        await hazard("H3-deleted-attachment-returns", "FIL-03, DB-06", ledger, [lost, present]);
    });

    await drill("kill A while it receives an upload, retry on B", async () => {
        for (const type of ["attachment", "send"]) {
            const ledger = lab.ledger(`kill-receiving-${type}`);
            const content = Buffer.alloc(2 * MIB, "k");
            const target = await reserve[type](ledger, "A", content.length);
            const before = scratch("A").length;
            const { answer } = await beginUpload("A", target, content);
            await until("A buffers the request", () => scratch("A").length === before + 1);
            await lab.replicaFault("A", "kill");
            assert.equal((await answer).status, undefined, "no answer");
            await holds(target.key, undefined, "nothing reached the storage");
            ok(await upload(ledger, "B", target, content));
            await lab.replicaFault("A", "restart");
            assert.equal(scratch("A").length, before + 1, "the scratch file of a killed process stays");
            await record(`kill-receiving-${type}`, ledger, [superseded, present]);
        }
        lab.event("scratch-leftover", { replica: "A", files: scratch("A").length });
    });

    await drill("kill A while it stores an upload, retry on B", async () => {
        for (const type of ["attachment", "send"]) {
            const content = s3 ? Buffer.alloc(6 * MIB, "k") : large("k");
            // The reservation and the partial bytes are compared on their own: the first is intact, the second isn't.
            const effectOn = (target) => type === "send" && !s3 ? racing(bytesEffect(target, content)) : bytesEffect(target, content);
            const prepare = async (ledger) => {
                const target = await reserve[type](ledger, "A", content.length);
                return { target, start: () => upload(ledger, "A", target, content, effectOn(target)) };
            };
            if (s3) {
                const ledger = lab.ledger(`kill-storing-${type}`);
                const { target, start } = await prepare(ledger);
                const gate = s3.hold("PART", target.key);
                const pending = start();
                await gate.arrived();
                await lab.replicaFault("A", "kill");
                gate.release("discard");
                assert.equal((await pending).outcome, "ambiguous-no-response");
                await holds(target.key, undefined, "an incomplete multipart upload isn't an object");
                ok(await upload(ledger, "B", target, content));
                const abandoned = (await s3.store.uploads(target.key)).length;
                assert.equal(abandoned, 1, "nobody aborts the multipart upload of a killed process");
                lab.event("hazard-observed", { name: "H4-abandoned-multipart-upload", owner: "FIL-04", type });
                await lab.replicaFault("A", "restart");
                await record(`kill-storing-${type}`, ledger, [superseded, "ambiguous-superseded", present]);
            } else {
                const early = {};
                const { ledger, target, pending, written } = await stopMidWrite(`kill-storing-${type}`, async (ledger) => {
                    const prepared = await prepare(ledger);
                    early.url = ok(await grant("B", prepared.target)).url;
                    return prepared;
                });
                assert.equal((await download("B", early.url)).bytes.length, written, "a link from before the upload already reads the incomplete file");
                await lab.replicaFault("A", "kill");
                assert.equal((await pending).outcome, "ambiguous-no-response");
                const { url } = ok(await grant("B", target));
                const { status, bytes } = await download("B", url);
                assert.deepEqual([status, bytes.length], [200, written], "B serves the truncated file as if it were complete");
                const retry = await upload(ledger, "B", target, content, { ...effectOn(target), expectedRejection: type === "send" });
                await lab.replicaFault("A", "restart");
                if (type === "attachment") {
                    ok(retry);
                    await record(`kill-storing-${type}`, ledger, [superseded, "ambiguous-superseded", present]);
                } else {
                    assert.match(ok(retry, 400).message, /already been uploaded/);
                    await hazard("H5-truncated-send-blocks-retry", "FIL-03", ledger, [present, partial, partial]);
                }
            }
        }
    });

    await drill("a write of a killed replica that the store completes late", s3Only, async () => {
        for (const type of ["attachment", "send"]) {
            const ledger = lab.ledger(`late-write-${type}`);
            const [old, retried] = [Buffer.alloc(1024, "o"), Buffer.alloc(1024, "n")];
            const target = await reserve[type](ledger, "A", 1024);
            const gate = s3.hold("PUT", target.key);
            const pending = upload(ledger, "A", target, old);
            await gate.arrived();
            await lab.replicaFault("A", "kill");
            assert.equal((await pending).outcome, "ambiguous-no-response");
            ok(await upload(ledger, "B", target, retried));
            gate.release();
            await lab.replicaFault("A", "restart");
            if (type === "attachment") {
                await until("the late write takes effect", async () => (await stored(target.key)).equals(old));
                await hazard("H6-late-write-replaces-attachment", "FIL-03", ledger, [superseded, "ambiguous-superseded", partial]);
            } else {
                await record(`late-write-${type}`, ledger, [superseded, "ambiguous-superseded", present]);
            }
        }
    });

    await drill("lifetime and signature of download links on both replicas", async () => {
        const ledger = lab.ledger("links");
        for (const [type, seconds] of [["attachment", 60], ["send", s3 ? 300 : 120]]) {
            const target = await reserve[type](ledger, "A", 4);
            ok(await upload(ledger, "B", target, "link"));
            for (const issuer of ["A", "B"]) {
                const { url } = ok(await grant(issuer, target));
                const status = async (link) => Promise.all(["A", "B"].map(async (replica) => (await download(replica, link)).status));
                if (s3) {
                    const { seconds: signed, expiresAt } = signedLifetime(url);
                    assert.equal(signed, seconds, "X-Amz-Expires");
                    const answer = async (link) => (await download("B", link)).status;
                    assert.equal(await answer(url), 200);
                    assert.equal(await answer(url.replace(target.file, (target.file[0] === "0" ? "1" : "0") + target.file.slice(1))), 403, "signed for this object only");
                    assert.equal(await answer(url.replace(/X-Amz-Expires=\d+/, "X-Amz-Expires=9999")), 403, "the lifetime is signed");
                    if (s3.real) continue;
                    // To the millisecond of the time that is signed. A real server has a drill of its own.
                    try {
                        s3.now = expiresAt - 1;
                        assert.equal(await answer(url), 200, `valid for ${seconds} seconds`);
                        s3.now = expiresAt;
                        assert.equal(await answer(url), 403, `expired after ${seconds} seconds`);
                    } finally {
                        s3.now = undefined;
                    }
                    continue;
                }
                const link = new URL(url);
                const query = type === "send" ? "t" : "token";
                const [header, payload] = link.searchParams.get(query).split(".");
                const claims = JSON.parse(Buffer.from(payload, "base64url"));
                assert.equal(claims.exp - claims.nbf, seconds);
                // The same link as a replica would sign it with its clock `offset` seconds ahead
                const signed = (offset) => {
                    const now = Math.floor(Date.now() / 1000) + offset;
                    const message = `${header}.${Buffer.from(JSON.stringify({ ...claims, nbf: now, exp: now + seconds })).toString("base64url")}`;
                    link.searchParams.set(query, `${message}.${sign("RSA-SHA256", Buffer.from(message), readFileSync(join(lab.data, "rsa_key.pem"))).toString("base64url")}`);
                    return link.href;
                };
                assert.deepEqual(await status(url), [200, 200]);
                assert.deepEqual(await status(signed(-seconds - 20)), [200, 200], "within the leeway of 30 seconds");
                assert.deepEqual(await status(signed(-seconds - 40)), [404, 404], "expired");
                assert.deepEqual(await status(signed(20)), [200, 200], "issued by a clock that is 20 seconds ahead");
                assert.deepEqual(await status(signed(45)), [404, 404], "issued by a clock that is 45 seconds ahead");
            }
        }
        await record("links", ledger, [superseded, present, superseded, present]);
    });

    await drill("the purge of a due Send and trashed item, with the workers of both replicas running", async () => {
        const ledger = lab.ledger("purge");
        const send = await reserveSend(ledger, "A", 4);
        ok(await upload(ledger, "A", send, "send"));
        const attachment = await reserveAttachment(ledger, "B", 4);
        ok(await upload(ledger, "B", attachment, "file"));
        ok(await mutate(setup, "A", { kind: "rows", rows: [["users", "true"]] }, "PUT", `/api/ciphers/${attachment.parent}/delete`));
        const links = [await workingLinks(send, "send"), await workingLinks(attachment, "file")];
        lab.seal(ledger);
        await verify({ name: "purge", ledger, expected: [superseded, present, superseded, present] }, "before-due");
        const schedule = { SEND_PURGE_SCHEDULE: "* * * * * *", TRASH_PURGE_SCHEDULE: "* * * * * *", TRASH_AUTO_DELETE_DAYS: "1", JOB_POLL_INTERVAL_MS: "50" };
        await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "restart", schedule)));
        await lab.db.sql(`UPDATE sends SET deletion_date = '2000-01-01' WHERE uuid = ${literal(send.parent)};
            UPDATE ciphers SET deleted_at = '2000-01-01' WHERE uuid = ${literal(attachment.parent)}`);
        const rows = [["sends", `uuid = ${literal(send.parent)}`], ["ciphers", `uuid = ${literal(attachment.parent)}`], ["attachments", `id = ${literal(attachment.file)}`]];
        await until("the workers purge both", async () => (await count(rows)).every((n) => n === 0));
        await until("no bytes are left", async () => !await stored(send.key) && !await stored(attachment.key));
        // Shows that both end up in the same state and that both schedulers ran, not which of them did the work, or how often.
        await Promise.all(["A", "B"].map((replica) => until(`the scheduler of ${replica} runs`, () => lab.server(replica).log.includes("Purging trashed ciphers"))));
        await assertGone(send, links[0]);
        await assertGone(attachment, links[1]);
        await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "restart")));
    });

    await drill("an icon in the shared cache is served by both replicas, and without it neither fails", localOnly, async () => {
        const icon = Buffer.from("89504e470d0a1a0a0000", "hex");
        const file = join(lab.data, "icon_cache", "icons.example.com.png");
        mkdirSync(dirname(file), { recursive: true });
        writeFileSync(file, icon);
        const fetchIcon = async (replica) => {
            const response = await fetch(`${lab.server(replica).url}/icons/icons.example.com/icon.png`);
            return [response.status, response.ok && Buffer.from(await response.arrayBuffer()).equals(icon)];
        };
        for (const replica of ["A", "B"]) assert.deepEqual(await fetchIcon(replica), [200, true]);
        rmSync(file);
        // No data of a vault is lost: a replica without the icon answers that it has none, or downloads it again.
        for (const replica of ["A", "B"]) assert.deepEqual(await fetchIcon(replica), [404, false]);
    });

    await drill("local links need the same key and origin on both replicas", localOnly, async () => {
        const ledger = lab.ledger("identity");
        const target = await reserveAttachment(ledger, "A", 4);
        ok(await upload(ledger, "A", target, "keys"));
        for (const [name, override] of [["key", { RSA_KEY_FILENAME: join(lab.dir, "other_key") }], ["origin", { DOMAIN: "http://other.example" }]]) {
            await lab.replicaFault("B", "restart", override);
            const { url } = ok(await grant("A", target));
            assert.deepEqual([(await download("A", url)).status, (await download("B", url)).status], [200, 404], `B has another ${name}`);
            lab.event("identity-mismatch", { name, grantedBy: "A", statusOnB: 404 });
        }
        await lab.replicaFault("B", "restart");
        await record("identity", ledger, [superseded, present]);
    });

    await drill("storage that is not shared fails in these ways", async () => {
        const own = (folder) => s3 ? s3.folder(`b-${folder}`) : join(lab.dir, "only-b", folder);
        await lab.replicaFault("B", "restart", { ATTACHMENTS_FOLDER: own("attachments"), SENDS_FOLDER: own("sends") });
        for (const type of ["attachment", "send"]) {
            const ledger = lab.ledger(`unshared-${type}`);
            const target = await reserve[type](ledger, "A", 4);
            ok(await upload(ledger, "A", target, "only"));
            const { url } = ok(await grant("B", target));
            assert.equal((await download("B", url)).status, 404, "B grants access to a file it doesn't have");
            await hazard(`unshared-${type}-written-on-A-lost-on-B`, "operator", ledger, [superseded, lost], "B");
            await reconcile(ledger.path, (effect, witness) => probe(effect, witness, "A"));

            const reserved = lab.ledger(`unshared-${type}-split`);
            const split = await reserve[type](reserved, "A", 4);
            ok(await upload(reserved, "B", split, "only"));
            await hazard(`unshared-${type}-reserved-on-A-uploaded-on-B`, "operator", reserved, [superseded, lost], "A");
            if (type === "send") {
                ok(await upload(setup, "A", { ...split, object: undefined }, "two!"));
                assert.equal((await download("B", ok(await grant("B", split)).url)).bytes.toString(), "only");
                assert.equal((await download("A", ok(await grant("A", split)).url)).bytes.toString(), "two!", "one Send with two contents");
            }

            const deletion = lab.ledger(`unshared-${type}-delete`);
            ok(await remove(deletion, "B", target));
            await holds(target.key, "only", "B reports the file as deleted, and A still has it");
            await hazard(`unshared-${type}-delete`, "operator", deletion, [lost]);
            await unstore(target.key);
        }
        await lab.replicaFault("B", "restart");
    });

    await drill("the qualification passes on the stub, and fails on a store that lies", stubOnly, async () => {
        const failing = async (mode, only) => {
            lab.serviceFault("s3", mode);
            try {
                const results = await qualify(s3.folder("qualification"), { only });
                return results.filter(({ result }) => result === "FAIL").map(({ name }) => name).sort();
            } finally {
                lab.serviceFault("s3", "ok");
                for (const key of s3.objects.keys()) if (key.startsWith("qualification/")) s3.objects.delete(key);
            }
        };
        assert.deepEqual(await failing("ok"), []);
        const basic = ["conditional-put", "read-after-write"];
        assert.deepEqual(await failing("drop", basic), basic);
        assert.deepEqual(await failing("keep", basic), ["cleanup", "read-after-write"]);
        const conditional = ["conditional-multipart-race", "conditional-put", "conditional-put-race"];
        assert.deepEqual(await failing("unconditional", conditional), conditional);
    });

    await drill("the real server refuses expired links", realOnly, async () => {
        for (const { type, seconds, last, denied } of await expiry) {
            lab.event("link-expired", { type, seconds, lastAccepted: last, firstDenied: denied });
            t.diagnostic(`${type}: X-Amz-Expires=${seconds}, last accepted ${last.at} s and refused ${denied.at} s after signing, with ${denied.status} ${denied.code}`);
            assert.equal(denied.status, 403);
            assert.ok(last.at > seconds - 2 && denied.at < seconds + 3, `${type} expires after ${seconds} seconds`);
        }
    });

    await drill("acknowledged files are present and intact after both replicas restart", async () => {
        await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "kill")));
        await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "restart")));
        await Promise.all(completed.map((scenario) => verify(scenario, "after-restart")));
        lab.event("final-comparison", { ledgers: completed.length });
    });
});
