// FIL-03: what an interrupted upload or deletion leaves behind on a standalone server with SQLite, on a local folder or on
// the S3 stub, and what repeating it does. See docs/ha/FIL-03-upload-delete-recovery.md.
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { s3Stub } from "../fault-environment/stubs.mjs";
import { EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, encrypted, signUp, until } from "./lib.mjs";

const S3 = process.env.VW_BASELINE_FILE_STORAGE === "s3";
const only = { skip: EXTERNAL_URL ? "needs the process, its database and its files"
    : process.env.VW_BASELINE_DATABASE_URL && "interrupts SQLite" };
const unprivileged = { skip: only.skip || !S3 && process.getuid?.() === 0 && "folder permissions don't stop root" };
const s3Only = { skip: only.skip || !S3 && "needs the S3 stub to hold a request" };
const localOnly = { skip: only.skip || S3 && "needs a local folder" };

const KEY = encrypted("file key");
const FILE_NAME = encrypted("file name");
const SMALL = 1024;
// Takes long enough to write to be stopped halfway
const LARGE = 24 * 1024 * 1024;
const MULTIPART = 6 * 1024 * 1024;
const CIPHER_UPDATE = 0;
const FOLDER = 7;
const SEND_DELETE = 14;
const fill = (letter, size = SMALL) => Buffer.alloc(size, letter);

function ok(answer, status = 200) {
    assert.equal(answer.status, status, JSON.stringify(answer.body));
    return answer.body;
}

async function setup(t, env = {}) {
    const root = mkdtempSync(join(tmpdir(), "vw-fil03-"));
    const store = S3 ? await s3Stub() : undefined;
    let server;
    let db;
    t.after(async () => {
        db?.close();
        await server?.stop();
        await store?.close();
        rmSync(root, { recursive: true, force: true });
    });
    const path = join(root, "db.sqlite3");
    const settings = {
        DATABASE_URL: `sqlite://${path}`, RSA_KEY_FILENAME: join(root, "rsa"), JOB_POLL_INTERVAL_MS: "0",
        ATTACHMENTS_FOLDER: store?.folder("attachments") ?? join(root, "attachments"),
        SENDS_FOLDER: store?.folder("sends") ?? join(root, "sends"),
        ...(store && { HTTP_PROXY: "http://127.0.0.1:9", HTTPS_PROXY: "http://127.0.0.1:9", NO_PROXY: "127.0.0.1" }),
        ...env,
    };
    server = await Server.start(settings);
    db = new DatabaseSync(path, { timeout: 1000 });
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "recovery");

    const object = (key) => {
        if (store) return store.objects.get(key);
        try {
            return readFileSync(join(root, key));
        } catch (error) {
            if (error.code === "ENOENT") return undefined;
            throw error;
        }
    };
    // Row and object together, in the words of the document
    const state = ({ kind, parent, file, key }) => {
        const size = kind === "attachment"
            ? db.prepare("SELECT file_size AS size FROM attachments WHERE id = ? AND cipher_uuid = ?").get(file, parent)?.size
            : db.prepare("SELECT json_extract(data, '$.size') AS size FROM sends WHERE uuid = ?").get(parent)?.size;
        const bytes = object(key);
        if (size === undefined) return bytes ? "Unreferenced" : "Gone";
        if (!bytes) return "Reserved";
        return bytes.length === Number(size) ? "Valid" : "Mismatch";
    };
    // Runs `action` while the storage refuses to remove the object
    async function failDeletion(target, action) {
        if (!store) {
            const folder = dirname(join(root, target.key));
            chmodSync(folder, 0o500);
            try {
                return await action();
            } finally {
                chmodSync(folder, 0o700);
            }
        }
        const gate = store.hold("DELETE", target.key);
        const pending = action();
        await gate.arrived();
        gate.release("error");
        return pending;
    }
    async function kill() {
        await server.terminate("SIGKILL");
        await server.restart(settings);
    }
    return { root, store, server, db, recorder, owner, object, state, failDeletion, kill };
}

async function item(owner) {
    return (await owner.ok("POST", "/api/ciphers", { type: 2, name: encrypted("item"), secureNote: { type: 0 } })).id;
}

const reserve = {
    async attachment(owner, size = SMALL, parent) {
        parent ??= await item(owner);
        const { url, attachmentId: file } = await owner.ok("POST", `/api/ciphers/${parent}/attachment/v2`,
            { key: KEY, fileName: FILE_NAME, fileSize: size });
        return { kind: "attachment", parent, file, url: `/api${url}`, key: `attachments/${parent}/${file}`,
            path: `/api/ciphers/${parent}/attachment/${file}`, absent: 400 };
    },
    async send(owner, size = SMALL) {
        const { url, sendResponse: { id: parent, file: { id: file } } } = await owner.ok("POST", "/api/sends/file/v2", {
            type: 1, authType: 2, key: KEY, name: encrypted("Send"), file: { fileName: FILE_NAME }, fileLength: size,
            deletionDate: owner.recorder.inOneWeek.toISOString(), disabled: false });
        return { kind: "send", parent, file, url: `/api${url}`, key: `sends/${parent}/${file}`, path: `/api/sends/${parent}`, absent: 404 };
    },
};
const KINDS = Object.keys(reserve);
const upload = (owner, target, content) => owner.upload(target.url, FILE_NAME, content);
const remove = (owner, target) => owner.call("DELETE", target.path);

async function uploaded(owner, kind, content = fill("o"), parent) {
    const target = await reserve[kind](owner, content.length, parent);
    ok(await upload(owner, target, content));
    return target;
}

// A link to download it, also if nothing was uploaded yet
async function grant(owner, { kind, file, path }) {
    if (kind === "attachment") return (await owner.ok("GET", path)).url;
    const { accessId } = await owner.ok("GET", path);
    const { body: { access_token: token } } = await owner.recorder.call("recipient", "POST", "/identity/connect/token", {
        form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: accessId },
    });
    return ok(await owner.recorder.call("recipient", "POST", `/api/sends/access/file/${file}`, { token })).url;
}

// Notifications up to a folder that is created after the action
async function typesAfter(owner, hub, action) {
    const answer = await action();
    const marker = await owner.ok("POST", "/api/folders", { name: encrypted("marker") });
    const messages = await hub.through((message) => message[4]?.[0]?.Type === FOLDER && message[4][0].Payload.Id === marker.id);
    return { answer, types: messages.slice(0, -1).flatMap((message) => message[4]?.[0]?.Type ?? []) };
}

const share = (owner, target, content, { key = KEY } = {}) => {
    const multipart = new FormData();
    if (key) multipart.append("key", key);
    multipart.append("data", new Blob([content]), FILE_NAME);
    return owner.call("POST", `${target.path}/share`, undefined, { multipart });
};

test("FIL-03 a reservation is Reserved until it is uploaded, and can be deleted twice", only, async (t) => {
    const { owner, state } = await setup(t);
    for (const kind of KINDS) {
        const target = await reserve[kind](owner);
        assert.equal(state(target), "Reserved");
        ok(await remove(owner, target));
        assert.equal(state(target), "Gone");
        ok(await remove(owner, target), target.absent);
        ok(await upload(owner, target, fill("x")), target.absent);
        assert.equal(state(target), "Gone", "an upload to a deleted reservation writes nothing");
    }
});

test("FIL-03 the size correction fails before the bytes", only, async (t) => {
    const { owner, db, state, object } = await setup(t);
    const target = await uploaded(owner, "attachment", fill("a"));
    db.exec("CREATE TRIGGER fil03 BEFORE UPDATE ON attachments BEGIN SELECT RAISE(ABORT, 'FIL-03'); END");
    const answer = await upload(owner, target, fill("b", SMALL + 1));
    db.exec("DROP TRIGGER fil03");
    assert.ok(answer.status >= 400);
    assert.equal(state(target), "Valid");
    assert.deepEqual(object(target.key), fill("a"), "the earlier bytes are whole");
    ok(await upload(owner, target, fill("b", SMALL + 1)));
    assert.equal(state(target), "Valid");
    assert.deepEqual(object(target.key), fill("b", SMALL + 1), "a standalone server replaces an attachment");
});

test("FIL-03 killed while it writes a local file", localOnly, async (t) => {
    const { owner, root, server, state, object, kill } = await setup(t);
    for (const kind of KINDS) {
        let target;
        // The signal can come too late, and then the upload is complete
        for (let attempt = 1; ; attempt++) {
            assert.ok(attempt <= 5, `INCONCLUSIVE: the ${kind} was complete each time`);
            target = await reserve[kind](owner, LARGE);
            const pending = upload(owner, target, fill("k", LARGE)).catch(() => undefined);
            const size = () => statSync(join(root, target.key), { throwIfNoEntry: false })?.size ?? 0;
            const deadline = Date.now() + 15_000;
            while (size() === 0) {
                assert.ok(Date.now() < deadline, "the write starts");
                await new Promise(setImmediate);
            }
            server.signal("SIGSTOP");
            if (size() < LARGE) {
                await kill();
                await pending;
                break;
            }
            server.signal("SIGCONT");
            ok(await pending);
        }
        assert.equal(state(target), "Mismatch", "a truncated file is at the final path");
        const retry = await upload(owner, target, fill("r", LARGE));
        if (kind === "attachment") {
            ok(retry);
            assert.equal(state(target), "Valid");
            assert.deepEqual(object(target.key), fill("r", LARGE));
        } else {
            assert.match(ok(retry, 400).message, /File has already been uploaded/);
            assert.equal(state(target), "Mismatch", "only its deletion resolves it");
        }
        ok(await remove(owner, target));
        assert.equal(state(target), "Gone");
    }
});

test("FIL-03 killed while S3 handles a write", s3Only, async (t) => {
    const { owner, store, state, object, kill } = await setup(t);
    for (const kind of KINDS) {
        for (const [operation, size] of [["PUT", SMALL], ["PART", MULTIPART], ["COMPLETE", MULTIPART]]) {
            for (const arrives of [false, true]) {
                const target = await reserve[kind](owner, size);
                const gate = store.hold(operation, target.key);
                const pending = upload(owner, target, fill("k", size)).catch(() => undefined);
                await gate.arrived();
                await kill();
                await pending;
                assert.equal(state(target), "Reserved", `${kind} ${operation}`);
                gate.release(arrives ? undefined : "discard");
                const appears = arrives && operation !== "PART";
                if (appears) await until("the late write takes effect", () => state(target) === "Valid");
                const retry = await upload(owner, target, fill("r", size));
                if (kind === "send" && appears) ok(retry, 400);
                else ok(retry);
                assert.equal(state(target), "Valid");
                assert.deepEqual(object(target.key), fill(kind === "send" && appears ? "k" : "r", size));
            }
        }
    }
});

test("FIL-03 a deletion while S3 stores the upload leaves an Unreferenced object", s3Only, async (t) => {
    const { owner, store, state } = await setup(t);
    for (const kind of KINDS) {
        const target = await reserve[kind](owner);
        const link = await grant(owner, target);
        assert.equal((await fetch(link)).status, 404);
        const gate = store.hold("PUT", target.key);
        const pending = upload(owner, target, fill("u"));
        await gate.arrived();
        ok(await remove(owner, target));
        assert.equal(state(target), "Gone");
        gate.release();
        ok(await pending);
        assert.equal(state(target), "Unreferenced");
        assert.equal((await fetch(link)).status, 200, "a link from before the deletion reads what was stored after it");
        ok(await remove(owner, target), target.absent);
    }
});

test("FIL-03 an upload of a wrong size deletes what was acknowledged", only, async (t) => {
    const { owner, store, state } = await setup(t);
    const wrong = fill("w", MULTIPART);
    const attachment = await uploaded(owner, "attachment");
    assert.match(ok(await upload(owner, attachment, wrong), 400).message, /size mismatch/);
    assert.equal(state(attachment), "Gone", "no object is looked for");

    const send = await uploaded(owner, "send");
    assert.match(ok(await upload(owner, send, wrong), 400).message, /already been uploaded/);
    assert.equal(state(send), "Valid");
    if (!store) return;

    // The one of a wrong size is told that there is no file, and then another upload is acknowledged
    const raced = await reserve.send(owner);
    const gate = store.hold("HEAD", raced.key, { answered: true });
    const pending = upload(owner, raced, wrong);
    await gate.arrived();
    ok(await upload(owner, raced, fill("a")));
    assert.equal(state(raced), "Valid");
    gate.release();
    assert.match(ok(await pending, 400).message, /size does not match/);
    assert.equal(state(raced), "Gone");
});

test("FIL-03 the actual size counts for the quota before the bytes are stored", s3Only, async (t) => {
    const { owner, store, state, db } = await setup(t, { USER_ATTACHMENT_LIMIT: "3" });
    const first = await reserve.attachment(owner);
    const second = await reserve.attachment(owner);
    const gate = store.hold("PUT", first.key);
    const pending = upload(owner, first, fill("q", 2 * SMALL));
    await gate.arrived();
    const used = () => db.prepare("SELECT SUM(file_size) AS size FROM attachments").get().size;
    assert.equal(used(), 3 * SMALL);
    assert.match(ok(await upload(owner, second, fill("q", 2 * SMALL)), 400).message, /limit/);
    gate.release();
    ok(await pending);
    ok(await upload(owner, second, fill("q")));
    assert.deepEqual([state(first), state(second)], ["Valid", "Valid"]);
    assert.equal(used(), 3 * SMALL);
});

// The stages, the condition for attachments, the abort and the check at the start are for HA mode only
test("FIL-03 the requests of a standalone server to S3", s3Only, async (t) => {
    const { owner, server, store } = await setup(t);
    assert.deepEqual(store.submissions, [], "nothing is asked at the start");
    for (const [kind, condition, looks, size] of KINDS.flatMap((kind) => [SMALL, MULTIPART].map((size) =>
        [kind, kind === "send" ? "*" : undefined, kind === "send" ? ["HEAD"] : [], size]))) {
        const start = store.submissions.length;
        const target = await uploaded(owner, kind, fill("s", size));
        ok(await remove(owner, target));
        const sent = store.submissions.slice(start);
        // A Send is deleted as a folder
        const removal = kind === "send" ? ["LIST", "DELETE"] : ["DELETE"];
        assert.deepEqual(sent.map(({ operation }) => operation),
            [...looks, ...(size === SMALL ? ["PUT"] : ["INITIATE", "PART", "PART", "COMPLETE"]), ...removal]);
        assert.ok(sent.filter(({ operation }) => ["PUT", "COMPLETE"].includes(operation)).every((write) => write.condition === condition));
    }
    assert.doesNotMatch(server.log, /File storage|File cleanup/);
});

test("FIL-03 an answer that S3 loses after the write", s3Only, async (t) => {
    const { owner, store, state } = await setup(t);
    for (const kind of KINDS) {
        for (const [operation, size] of [["PUT", SMALL], ["COMPLETE", MULTIPART]]) {
            const target = await reserve[kind](owner, size);
            const gate = store.hold(operation, target.key, { answered: true });
            const pending = upload(owner, target, fill("l", size));
            await gate.arrived();
            gate.release("discard");
            ok(await pending, 400);
            assert.equal(state(target), "Valid", "stored, but never acknowledged");
            ok(await upload(owner, target, fill("l", size)), kind === "send" ? 400 : 200);
            assert.equal(state(target), "Valid");
        }
    }
});

test("FIL-03 a deletion that is interrupted before or after its commit", only, async (t) => {
    const { owner, db, state, store, kill } = await setup(t);
    for (const [kind, table] of [["attachment", "attachments"], ["send", "sends"]]) {
        const target = await uploaded(owner, kind);
        db.exec(`CREATE TRIGGER fil03 BEFORE DELETE ON ${table} BEGIN SELECT RAISE(ABORT, 'FIL-03'); END`);
        const answer = await remove(owner, target);
        db.exec("DROP TRIGGER fil03");
        assert.ok(answer.status >= 400);
        assert.equal(state(target), "Valid", "nothing is removed without the commit");
        if (!store) {
            ok(await remove(owner, target));
            assert.equal(state(target), "Gone");
            continue;
        }
        const gate = store.hold("DELETE", target.key);
        const pending = remove(owner, target).catch(() => undefined);
        await gate.arrived();
        assert.equal(state(target), "Unreferenced", "the row goes before the bytes");
        await kill();
        gate.release("discard");
        await pending;
        assert.equal(state(target), "Unreferenced");
        ok(await remove(owner, target), target.absent);
        assert.equal(state(target), "Unreferenced", "the same request doesn't find it again");
        for (let round = 0; round < 2; round++) {
            assert.equal((await store.store.request("DELETE", target.key)).status, 204);
            assert.equal(state(target), "Gone");
        }
    }
});

test("FIL-03 a deletion whose bytes can't be removed", unprivileged, async (t) => {
    const { owner, state, failDeletion } = await setup(t);
    const hub = await owner.hub(t);
    for (const kind of KINDS) {
        const target = await uploaded(owner, kind);
        await typesAfter(owner, hub, () => undefined);
        const { answer, types } = await typesAfter(owner, hub, () => failDeletion(target, () => remove(owner, target)));
        ok(answer, 400);
        assert.equal(state(target), "Unreferenced");
        assert.deepEqual(types, [kind === "attachment" ? CIPHER_UPDATE : SEND_DELETE], "the deletion is committed, so the other devices are told");
        ok(await remove(owner, target), target.absent);
    }
});

test("FIL-03 an interrupted account deletion continues with the same request", unprivileged, async (t) => {
    const { owner, state, failDeletion } = await setup(t);
    const targets = [await uploaded(owner, "send"), await uploaded(owner, "attachment"), await uploaded(owner, "attachment")];
    const removeAccount = () => owner.call("DELETE", "/api/accounts", { masterPasswordHash: PASSWORD_HASH });
    ok(await failDeletion(targets[0], removeAccount), 400);
    assert.deepEqual(targets.map(state), ["Unreferenced", "Valid", "Valid"]);
    ok(await removeAccount());
    assert.deepEqual(targets.map(state), ["Unreferenced", "Gone", "Gone"]);
});

test("FIL-03 a refused or interrupted legacy share", only, async (t) => {
    const { owner, db, state, store } = await setup(t, { USER_ATTACHMENT_LIMIT: "3" });
    const hub = await owner.hub(t);
    const rows = (parent) => db.prepare("SELECT id FROM attachments WHERE cipher_uuid = ?").all(parent).map(({ id }) => id);

    for (const [content, options] of [[fill("n"), { key: null }], [fill("n", 4 * SMALL), {}]]) {
        const old = await uploaded(owner, "attachment");
        ok(await share(owner, old, content, options), 400);
        // Today the old attachment is deleted before the new one is looked at
        assert.equal(state(old), "Gone");
        assert.deepEqual(rows(old.parent), []);
    }

    const old = await uploaded(owner, "attachment");
    await typesAfter(owner, hub, () => undefined);
    const { answer, types } = await typesAfter(owner, hub, () => share(owner, old, fill("n")));
    ok(answer);
    assert.deepEqual(types, [CIPHER_UPDATE, CIPHER_UPDATE]);
    assert.equal(state(old), "Gone");
    const [file] = rows(old.parent);
    const replacement = { ...old, file, key: `attachments/${old.parent}/${file}`, path: old.path.replace(old.file, file) };
    assert.equal(state(replacement), "Valid");
    if (!store) return;

    // Of two at the same time, the second doesn't find the old one any more
    const gate = store.hold("PUT", `attachments/${old.parent}/`);
    const pending = share(owner, replacement, fill("1"));
    await gate.arrived();
    ok(await share(owner, replacement, fill("2")), 400);
    gate.release();
    ok(await pending);
    assert.equal(rows(old.parent).length, 1);

    // The storage fails: the new one is a reservation, and the old one is gone
    const [current] = rows(old.parent).map((id) => ({ ...old, file: id, key: `attachments/${old.parent}/${id}`, path: old.path.replace(old.file, id) }));
    const failing = store.hold("PUT", `attachments/${old.parent}/`);
    const failed = share(owner, current, fill("3"));
    await failing.arrived();
    failing.release("error");
    ok(await failed, 400);
    assert.equal(state(current), "Gone");
    const [absent] = rows(old.parent);
    assert.equal(state({ ...current, file: absent, key: `attachments/${old.parent}/${absent}` }), "Reserved");
});
