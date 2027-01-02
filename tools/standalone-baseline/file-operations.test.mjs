// FIL-01 drives the same file APIs through the filesystem and the loopback S3 service.
import assert from "node:assert/strict";
import { sign } from "node:crypto";
import { chmod, mkdir, mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";

import { s3Fixture } from "./file-storage.mjs";
import { join as joinOrganization } from "./through-proxy.mjs";
import {
    EXTERNAL_URL, PASSWORD_HASH, Recorder, Server, encrypted, matchesExpected, signUp, until,
} from "./lib.mjs";

const S3 = process.env.VW_BASELINE_FILE_STORAGE === "s3";
const managed = { skip: EXTERNAL_URL && "needs server configuration and object access" };
const sqlite = { skip: managed.skip || process.env.VW_BASELINE_DATABASE_URL && "needs SQLite fault injection" };
const CONTENT = "synthetic file";
const SHORT_CONTENT = CONTENT.slice(0, 5);
const FIRST_PART = 5 * 1024 * 1024;
const LAST_PART = 1024 * 1024;
const FILE_NAME = encrypted("file name");
const KEY = encrypted("file key");
const PAST = "2000-01-01T00:00:00Z";
const TYPE = {
    cipher: 0, cipherCreate: 1, hardDelete: 2, ciphers: 4, vault: 5, folder: 7, logout: 11,
    sendCreate: 12, sendUpdate: 13, sendDelete: 14,
};

async function setup(t, { quotas = false, jobs = false, events = false } = {}) {
    const root = EXTERNAL_URL ? undefined : await mkdtemp(join(tmpdir(), "vw-fil01-"));
    let server;
    t.after(async () => {
        await server?.stop();
        if (root) await rm(root, { recursive: true, force: true });
    });
    const store = S3 && root ? await s3Fixture(t) : undefined;
    const db = root && !process.env.VW_BASELINE_DATABASE_URL ? join(root, "db.sqlite3") : undefined;
    const rsa = root && join(root, "rsa");
    const env = {
        JOB_POLL_INTERVAL_MS: "0",
        ...(events && { ORG_EVENTS_ENABLED: "true" }),
        ...(db && { DATABASE_URL: `sqlite://${db}` }),
        ...(root && {
            RSA_KEY_FILENAME: rsa,
            ATTACHMENTS_FOLDER: store?.uri("attachments") ?? join(root, "attachments"),
            SENDS_FOLDER: store?.uri("sends") ?? join(root, "sends"),
        }),
        ...(store && { HTTP_PROXY: "http://127.0.0.1:9", HTTPS_PROXY: "http://127.0.0.1:9", NO_PROXY: "127.0.0.1" }),
        ...(quotas && { USER_ATTACHMENT_LIMIT: "2048", ORG_ATTACHMENT_LIMIT: "1", USER_SEND_LIMIT: "1" }),
        ...(jobs && { JOB_POLL_INTERVAL_MS: "50", SEND_PURGE_SCHEDULE: "* * * * * *",
            TRASH_PURGE_SCHEDULE: "* * * * * *", TRASH_AUTO_DELETE_DAYS: "1" }),
    };
    server = await Server.start(env);
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "file-owner");
    const bytes = async (key) => {
        if (store) return store.objects.get(key)?.toString() ?? null;
        try {
            return (await readFile(join(root, key))).toString();
        } catch (error) {
            if (error.code === "ENOENT") return null;
            throw error;
        }
    };
    return { server, recorder, owner, store, root, db, rsa, bytes };
}

const note = (name, extra) => ({
    type: 2, name: encrypted(name), favorite: false, secureNote: { type: 0 }, ...extra,
});
const cipherPath = (id) => `/api/ciphers/${id}`;
const attachmentPath = (id, file = "") => `${cipherPath(id)}/attachment${file ? `/${file}` : ""}`;
const sendPath = (id) => `/api/sends/${id}`;
const reserve = (device, id, size = CONTENT.length) =>
    device.call("POST", attachmentPath(id, "v2"), { key: KEY, fileName: FILE_NAME, fileSize: size });
const legacy = (device, id, content = CONTENT, key = KEY) => {
    const multipart = new FormData();
    if (key !== null) multipart.append("key", key);
    multipart.append("data", new Blob([content]), FILE_NAME);
    return device.call("POST", attachmentPath(id), undefined, { multipart });
};
const sendData = (recorder, extra) => ({
    type: 1, authType: 2, key: KEY, name: encrypted("file Send"), file: { fileName: FILE_NAME },
    fileLength: CONTENT.length, deletionDate: recorder.inOneWeek.toISOString(), disabled: false, ...extra,
});
const reserveSend = (owner, extra) => owner.call("POST", "/api/sends/file/v2", sendData(owner.recorder, extra));
const accessToken = (recorder, send) => recorder.call("recipient", "POST", "/identity/connect/token", {
    form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: send.accessId },
});
const access = (recorder, token, file) => recorder.call("recipient", "POST",
    file ? `/api/sends/access/file/${file}` : "/api/sends/access", { token });
const download = (recorder, url) => recorder.call("recipient", "GET", url, { redirect: "manual" });
const upload = (device, record, content = CONTENT, name = FILE_NAME) => device.upload(`/api${record.url}`, name, content);

function expectStatus(answer, status) {
    assert.equal(answer.status, status, JSON.stringify(answer.body));
    return answer.body;
}

const event = (message) => message[4]?.[0];

async function messages(owner, hub) {
    const marker = await owner.ok("POST", "/api/folders", { name: encrypted("file ordering marker") });
    return (await hub.through((message) => event(message)?.Type === TYPE.folder && event(message).Payload.Id === marker.id))
        .slice(0, -1).flatMap((message) => event(message) ? [event(message)] : []);
}

async function observe(owner, hub, action, types) {
    const answer = await action();
    const events = await messages(owner, hub);
    assert.deepEqual(events.map(({ Type }) => Type), types, "notifications through the folder marker");
    return answer;
}

function linkShape(url, fixture, kind, id, file) {
    const link = new URL(url);
    const s3 = link.searchParams.has("X-Amz-Signature");
    if (!EXTERNAL_URL) assert.equal(s3, S3);
    if (s3) {
        if (fixture.store) {
            assert.equal(link.origin, fixture.store.endpoint);
            assert.equal(link.pathname, fixture.store.objectPath(`${kind}/${id}/${file}`));
            assert.match(link.searchParams.get("X-Amz-Credential"), /^fixture-key\/\d{8}\/us-west-2\/s3\/aws4_request$/);
        } else {
            assert.ok(link.pathname.endsWith(`/${id}/${file}`), link.pathname);
        }
        assert.equal(link.searchParams.get("X-Amz-Algorithm"), "AWS4-HMAC-SHA256");
        assert.match(link.searchParams.get("X-Amz-Date"), /^\d{8}T\d{6}Z$/);
        assert.equal(link.searchParams.get("X-Amz-SignedHeaders"), "host");
        assert.match(link.searchParams.get("X-Amz-Signature"), /^[0-9a-f]{64}$/);
        const seconds = Number(link.searchParams.get("X-Amz-Expires"));
        assert.equal(seconds, kind === "attachments" ? 60 : 300, "S3 download lifetime in seconds");
        return { shape: "direct presigned URL", seconds };
    }

    assert.equal(link.origin, new URL(fixture.server.url).origin);
    const prefix = new URL(fixture.server.url).pathname.replace(/\/$/, "");
    const [path, query, issuer, sub, seconds] = kind === "attachments"
        ? [`/attachments/${id}/${file}`, "token", "file_download", id, 60]
        : [`/api/sends/${id}/${file}`, "t", "send", `${id}/${file}`, 120];
    assert.equal(link.pathname, prefix + path);
    const token = link.searchParams.get(query);
    assert.match(token, /^[\w-]+\.[\w-]+\.[\w-]+$/);
    const [header, payload] = token.split(".").slice(0, 2).map((encoded) => JSON.parse(Buffer.from(encoded, "base64url")));
    assert.equal(header.alg, "RS256");
    assert.equal(payload.iss, `${link.origin}|${issuer}`);
    assert.equal(payload.sub, sub);
    if (kind === "attachments") assert.equal(payload.file_id, file);
    assert.equal(payload.exp - payload.nbf, seconds, "local download lifetime in seconds");
    return { shape: "application download token", seconds };
}

async function expiredLocalLink(fixture, url, query) {
    const link = new URL(url);
    const [header, payload] = link.searchParams.get(query).split(".");
    const claims = JSON.parse(Buffer.from(payload, "base64url"));
    const now = Math.floor(Date.now() / 1000);
    claims.nbf = now - 300;
    claims.exp = now - 120;
    const message = `${header}.${Buffer.from(JSON.stringify(claims)).toString("base64url")}`;
    const signature = sign("RSA-SHA256", Buffer.from(message), await readFile(`${fixture.rsa}.pem`));
    link.searchParams.set(query, `${message}.${signature.toString("base64url")}`);
    return link.href;
}

const wire = ({ status, headers }) => ({ status, headers });

function snapshot(t, name, value) {
    matchesExpected(t, `fil-01.${S3 ? "s3" : "fs"}.${name}`, value);
}

async function attach(owner, id) {
    const record = expectStatus(await reserve(owner, id), 200);
    expectStatus(await upload(owner, record), 200);
    return record;
}

async function fileSend(owner, extra) {
    const record = expectStatus(await reserveSend(owner, extra), 200);
    expectStatus(await upload(owner, record), 200);
    return record.sendResponse;
}

async function seedShortFile(fixture, key) {
    const destination = join(fixture.root, key);
    await mkdir(dirname(destination), { recursive: true });
    await writeFile(destination, SHORT_CONTENT);
}

async function assertLocalScope(recorder, original, destination, query) {
    const wrong = new URL(destination);
    wrong.searchParams.set(query, new URL(original).searchParams.get(query));
    expectStatus(await download(recorder, wrong.href), 404);
}

async function assertMultipart(store, key, action, content, condition) {
    const start = store.requests.length;
    expectStatus(await action(), 200);
    const parts = store.requests.slice(start).filter((request) => request.key === key && request.operation !== "HEAD");
    assert.deepEqual(parts.map(({ operation, ifNoneMatch, size }) => [operation, ifNoneMatch, size ?? null]), [
        ["INITIATE", null, null], ["PART", null, FIRST_PART], ["PART", null, LAST_PART], ["COMPLETE", condition, null],
    ]);
    assert.ok(store.objects.get(key)?.equals(content), "completed multipart object matches the upload");
}

test("FIL-01 attachment reservation, upload, links and single deletion", async (t) => {
    const fixture = await setup(t);
    const { recorder, owner, store } = fixture;
    const { id } = await owner.ok("POST", "/api/ciphers", note("attachment"));
    const hub = await owner.hub(t);
    const stored = (file) => `attachments/${id}/${file}`;
    const ownerCipher = () => owner.ok("GET", cipherPath(id));
    const reservation = await observe(owner, hub, () => reserve(owner, id, CONTENT.length + 1), [TYPE.cipher]);
    const record = expectStatus(reservation, 200);
    const file = record.attachmentId;
    const key = stored(file);
    assert.equal(record.fileUploadType, 0);
    assert.equal(record.url, `/ciphers/${id}/attachment/${file}`);
    const listed = (await ownerCipher()).attachments[0];
    assert.equal(listed.id, file);
    assert.equal(listed.size, String(CONTENT.length + 1));
    if (store) assert.equal(store.requests.length, 0, "reservation doesn't contact S3");
    const grant = () => owner.call("GET", attachmentPath(id, file));
    const pending = expectStatus(await grant(), 200);
    assert.equal(listed.url, `${fixture.server.url}/attachments/${id}/${file}`);
    expectStatus(await download(recorder, listed.url), 422);
    expectStatus(await download(recorder, pending.url), 404);

    const write = () => upload(owner, record);
    const put = await observe(owner, hub, () => store ? store.whilePaused("PUT", key, write, async () => {
        assert.equal((await ownerCipher()).attachments[0].size, String(CONTENT.length), "size changed before PUT");
        assert.equal(await fixture.bytes(key), null);
        assert.deepEqual(await messages(owner, hub), []);
    }) : write(), []);
    expectStatus(put, 200);
    assert.equal((await ownerCipher()).attachments[0].size, String(CONTENT.length));
    const requestsBeforeGrant = store?.requests.length;
    const signed = await grant();
    const { url } = expectStatus(signed, 200);
    if (store) assert.equal(store.requests.length, requestsBeforeGrant, "presigning doesn't test the object");
    const link = linkShape(url, fixture, "attachments", id, file);
    const get = await download(recorder, url);
    assert.equal(expectStatus(get, 200), CONTENT);
    if (!EXTERNAL_URL && !store) {
        expectStatus(await download(recorder, await expiredLocalLink(fixture, url, "token")), 404);
    }

    const replace = await observe(owner, hub, () => upload(owner, record, "replacement"), []);
    expectStatus(replace, 200);
    assert.equal(expectStatus(await download(recorder, url), 200), "replacement", "old grant reads overwritten bytes");

    const remove = () => owner.call("DELETE", attachmentPath(id, file));
    const deleted = await observe(owner, hub, () => store ? store.whilePaused("DELETE", key, remove, async () => {
        assert.equal((await ownerCipher()).attachments?.length ?? 0, 0, "attachment SQL delete precedes object delete");
        assert.equal(await fixture.bytes(key), "replacement");
        assert.deepEqual(await messages(owner, hub), []);
    }) : remove(), [TYPE.cipher]);
    expectStatus(deleted, 200);
    assert.equal((await ownerCipher()).attachments?.length ?? 0, 0);
    assert.equal((await grant()).status, 400);
    const oldGrant = await download(recorder, url);
    expectStatus(oldGrant, 404);

    // Record actual response headers as well as the storage-side requests. The links are independently compared above.
    if (!EXTERNAL_URL) snapshot(t, "attachments", {
        reservation: wire(reservation), put: wire(put), grant: wire(signed), link,
        download: wire(get), delete: wire(deleted), afterDelete: wire(oldGrant),
        storage: store?.requests.map(({ operation, status }) => [operation, status]),
    });

    if (store) {
        const puts = store.requests.filter(({ operation, key: object }) => operation === "PUT" && object === key);
        assert.deepEqual(puts.map(({ ifNoneMatch }) => ifNoneMatch), [null, null], "attachment PUTs permit overwrite");
        const content = Buffer.alloc(FIRST_PART + LAST_PART, "a");
        const large = expectStatus(await observe(owner, hub, () => reserve(owner, id, content.length), [TYPE.cipher]), 200);
        await assertMultipart(store, stored(large.attachmentId),
            () => observe(owner, hub, () => upload(owner, large, content), []), content, null);
    } else if (!EXTERNAL_URL) {
        const second = expectStatus(await observe(owner, hub, () => reserve(owner, id), [TYPE.cipher]), 200);
        await seedShortFile(fixture, stored(second.attachmentId));
        const other = expectStatus(await getAttachment(owner, id, second), 200);
        assert.equal(other.size, String(CONTENT.length));
        assert.equal(expectStatus(await download(recorder, other.url), 200), SHORT_CONTENT);
        await assertLocalScope(recorder, url, other.url, "token");
        expectStatus(await observe(owner, hub, () => upload(owner, second), []), 200);
        assert.equal(expectStatus(await download(recorder, other.url), 200), CONTENT, "v2 retry replaces short bytes");
    }
});

test("FIL-01 file Send reservation, upload, counted grants and validity windows", async (t) => {
    const fixture = await setup(t);
    const { recorder, owner, store } = fixture;
    const hub = await owner.hub(t);
    if (!EXTERNAL_URL) {
        const oversized = await observe(owner, hub, () => reserveSend(owner, { fileLength: 550_502_401 }), []);
        assert.match(expectStatus(oversized, 400).message, /size|limit/);
        assert.deepEqual((await owner.ok("GET", "/api/sends")).data, []);
    }
    const record = expectStatus(await observe(owner, hub, () => reserveSend(owner, { maxAccessCount: 2 }), []), 200);
    const send = record.sendResponse;
    const { id: file } = send.file;
    const key = `sends/${send.id}/${file}`;
    const ownerSend = () => owner.ok("GET", sendPath(send.id));
    const token = expectStatus(await accessToken(recorder, send), 200).access_token;
    const recipient = (file) => access(recorder, token, file);
    assert.equal(record.fileUploadType, 0);
    assert.equal(record.url, `/sends/${send.id}/file/${file}`);
    if (store) assert.equal(store.requests.length, 0, "Send reservation doesn't contact S3");

    expectStatus(await observe(owner, hub, () => recipient(), [TYPE.sendUpdate]), 200);
    assert.equal((await ownerSend()).accessCount, 0);
    const pending = expectStatus(await observe(owner, hub, () => recipient(file), [TYPE.sendUpdate]), 200);
    assert.equal((await ownerSend()).accessCount, 1, "issuing a link consumes a use before GET");
    expectStatus(await download(recorder, pending.url), 404);

    const write = () => upload(owner, record);
    const put = await observe(owner, hub, () => store ? store.whilePaused("PUT", key, write, async () => {
        assert.equal((await ownerSend()).file.size, String(CONTENT.length));
        assert.equal(await fixture.bytes(key), null);
        assert.deepEqual(await messages(owner, hub), []);
    }) : write(), [TYPE.sendCreate]);
    expectStatus(put, 200);
    if (store) {
        assert.equal(store.requests.find((entry) => entry.operation === "PUT" && entry.key === key)?.ifNoneMatch,
            "*", "Send PUT is conditional on object absence");
    }
    expectStatus(await observe(owner, hub, write, []), 400);

    const beforeGrant = store?.requests.length;
    const granted = await observe(owner, hub, () => recipient(file), [TYPE.sendUpdate]);
    const { url } = expectStatus(granted, 200);
    if (store) assert.equal(store.requests.length, beforeGrant, "file grant doesn't contact S3");
    assert.equal((await ownerSend()).accessCount, 2);
    const link = linkShape(url, fixture, "sends", send.id, file);
    const get = await download(recorder, url);
    assert.equal(expectStatus(get, 200), CONTENT);
    assert.equal(expectStatus(await download(recorder, url), 200), CONTENT, "a repeat GET doesn't consume another use");
    assert.equal((await ownerSend()).accessCount, 2);
    if (!EXTERNAL_URL && !store) expectStatus(await download(recorder, await expiredLocalLink(fixture, url, "t")), 404);
    const limited = await observe(owner, hub, () => recipient(file), []);
    expectStatus(limited, 404);
    expectStatus(await observe(owner, hub, () => recipient(), [TYPE.sendUpdate]), 200);

    const validity = {};
    const cutoffs = { disabled: true, expirationDate: PAST, ...(!EXTERNAL_URL && { deletionDate: PAST }) };
    for (const [field, value] of Object.entries(cutoffs)) {
        // Reset the limit so that ignoring a cutoff cannot give the same 404 for a different reason.
        const edited = sendData(recorder, { [field]: value, file: null });
        expectStatus(await observe(owner, hub, () => owner.call("PUT", sendPath(send.id), edited), [TYPE.sendUpdate]), 200);
        validity[field] = [
            (await observe(owner, hub, () => recipient(), [])).status,
            (await observe(owner, hub, () => recipient(file), [])).status,
            (await accessToken(recorder, send)).status,
        ];
        assert.deepEqual(validity[field], [404, 404, 404], `new access after changing ${field}`);
        assert.equal((await ownerSend()).accessCount, 2);
        assert.equal(expectStatus(await download(recorder, url), 200), CONTENT, "existing grants survive validity changes");
    }

    const remove = () => owner.call("DELETE", sendPath(send.id));
    const deleted = await observe(owner, hub, () => store ? store.whilePaused("DELETE", key, remove, async () => {
        expectStatus(await owner.call("GET", sendPath(send.id)), 404);
        // SQL withdrawal commits before potentially slow object cleanup.
        assert.equal(await fixture.bytes(key), CONTENT);
        assert.deepEqual(await messages(owner, hub), []);
    }) : remove(), [TYPE.sendDelete]);
    expectStatus(deleted, 200);
    expectStatus(await owner.call("GET", sendPath(send.id)), 404);
    const oldGrant = await download(recorder, url);
    expectStatus(oldGrant, 404);

    if (!EXTERNAL_URL) snapshot(t, "sends", {
        put: wire(put), grant: wire(granted), link, download: wire(get),
        limited: wire(limited), validity, delete: wire(deleted), afterDelete: wire(oldGrant),
        storage: store?.requests.map(({ operation, status }) => [operation, status]),
    });

    if (store) {
        const race = expectStatus(await reserveSend(owner), 200);
        const raceKey = sendKey(race.sendResponse);
        const result = await observe(owner, hub, () => store.whilePaused("PUT", raceKey, () => upload(owner, race), () => {
            store.objects.set(raceKey, Buffer.from("competing write"));
        }), []);
        expectStatus(result, 400);
        assert.equal(store.requests.find((entry) => entry.operation === "PUT" && entry.key === raceKey)?.status, 412);
        assert.equal(await fixture.bytes(raceKey), "competing write", "conditional PUT preserves the competing object");

        const content = Buffer.alloc(FIRST_PART + LAST_PART, "s");
        const large = expectStatus(await observe(owner, hub, () => reserveSend(owner, { fileLength: content.length }), []), 200);
        await assertMultipart(store, sendKey(large.sendResponse),
            () => observe(owner, hub, () => upload(owner, large, content), [TYPE.sendCreate]), content, "*");
    } else if (!EXTERNAL_URL) {
        const second = expectStatus(await observe(owner, hub, () => reserveSend(owner), []), 200);
        const row = second.sendResponse;
        await seedShortFile(fixture, sendKey(row));
        const retry = await observe(owner, hub, () => upload(owner, second), []);
        assert.match(expectStatus(retry, 400).message, /File has already been uploaded/);
        assert.equal((await owner.ok("GET", sendPath(row.id))).file.size, String(CONTENT.length));
        const secondToken = expectStatus(await accessToken(recorder, row), 200).access_token;
        const other = expectStatus(await observe(owner, hub,
            () => access(recorder, secondToken, row.file.id), [TYPE.sendUpdate]), 200);
        assert.equal(expectStatus(await download(recorder, other.url), 200), SHORT_CONTENT);
        await assertLocalScope(recorder, url, other.url, "t");
    }
});

async function organizationCipher(owner) {
    const org = await owner.ok("POST", "/api/organizations", {
        name: "File fixture organization", billingEmail: owner.account.email,
        collectionName: encrypted("collection"), key: KEY,
        keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("org private key") }, planType: 0,
    });
    const { data: [collection] } = await owner.ok("GET", `/api/organizations/${org.id}/collections`);
    const cipher = await owner.ok("POST", "/api/ciphers/create", {
        cipher: note("organization file", { organizationId: org.id }),
        collectionIds: [collection.id],
    });
    const purge = () => owner.call("POST", `/api/ciphers/purge?organizationId=${org.id}`,
        { masterPasswordHash: PASSWORD_HASH });
    return { cipher, purge, org, collection };
}

const files = (cipher) => cipher.attachments ?? [];
const attachmentKey = (cipherId, record) => `attachments/${cipherId}/${record.attachmentId}`;
const sendKey = (row) => `sends/${row.id}/${row.file.id}`;
const getAttachment = (owner, id, record) => owner.call("GET", attachmentPath(id, record.attachmentId));
const deleteAttachment = (owner, id, record) => owner.call("DELETE", attachmentPath(id, record.attachmentId));

test("FIL-01 size, quota, mismatch and legacy upload", managed, async (t) => {
    const fixture = await setup(t, { quotas: true });
    const { recorder, owner, store, bytes } = fixture;
    const { id } = await owner.ok("POST", "/api/ciphers", note("limits"));
    const { cipher: orgCipher } = await organizationCipher(owner);
    const hub = await owner.hub(t);
    const ownerCipher = () => owner.ok("GET", cipherPath(id));
    const statuses = {};
    const rejected = async (name, action, error, types = []) => {
        const answer = await observe(owner, hub, action, types);
        assert.match(expectStatus(answer, 400).message, error);
        statuses[name] = wire(answer);
    };

    await rejected("negative attachment", () => reserve(owner, id, -1), /negative/);
    await rejected("absolute cap", () => reserve(owner, id, 550_502_401), /525 MB/);
    await rejected("personal attachment quota", () => reserve(owner, id, 2048 * 1024 + 1), /storage limit exceeded/);
    await rejected("organization attachment quota", () => reserve(owner, orgCipher.id, 1025), /storage limit exceeded/);
    await rejected("missing legacy key", () => legacy(owner, id, CONTENT, null), /No attachment key/);
    assert.equal(files(await ownerCipher()).length, 0);
    if (store) assert.equal(store.requests.length, 0);

    const quota = expectStatus(await observe(owner, hub, () => reserve(owner, id, 2048 * 1024), [TYPE.cipher]), 200);
    await rejected("reservation counts against quota", () => legacy(owner, id), /storage limit reached/);
    await observe(owner, hub, () => deleteAttachment(owner, id, quota), [TYPE.cipher]);

    const legacyWrite = () => legacy(owner, id);
    const created = await observe(owner, hub, () => store
        ? store.whilePaused("PUT", `attachments/${id}/`, legacyWrite, async (key) => {
            const [row] = files(await ownerCipher());
            assert.equal(row.id, key.split("/").at(-1), "legacy attachment metadata is saved before its PUT");
            assert.equal(row.size, String(CONTENT.length));
            assert.equal(await bytes(key), null);
            assert.deepEqual(await messages(owner, hub), []);
        }) : legacyWrite(), [TYPE.cipher]);
    const [row] = files(expectStatus(created, 200));
    assert.equal(await bytes(`attachments/${id}/${row.id}`), CONTENT);
    const signed = await owner.ok("GET", attachmentPath(id, row.id));
    assert.equal(expectStatus(await download(recorder, signed.url), 200), CONTENT);

    const edge = expectStatus(await observe(owner, hub, () =>
        reserve(owner, id, 1024 * 1024 + CONTENT.length), [TYPE.cipher]), 200);
    expectStatus(await observe(owner, hub, () => upload(owner, edge), []), 200);
    assert.equal((await owner.ok("GET", attachmentPath(id, edge.attachmentId))).size, String(CONTENT.length));

    const mismatch = expectStatus(await observe(owner, hub, () =>
        reserve(owner, id, 1024 * 1024 + CONTENT.length + 1), [TYPE.cipher]), 200);
    await rejected("attachment outside leeway", () => upload(owner, mismatch), /size mismatch/);
    expectStatus(await getAttachment(owner, id, mismatch), 400);
    assert.equal(await bytes(attachmentKey(id, mismatch)), null);

    await rejected("legacy Send creation", () => owner.call("POST", "/api/sends", sendData(recorder)), /file\/v2/);
    await rejected("negative Send", () => reserveSend(owner, { fileLength: -1 }), /negative/);
    await rejected("Send quota", () => reserveSend(owner, { fileLength: 1025 }), /storage limit exceeded/);
    await rejected("Send deletion horizon", () => reserveSend(owner, { deletionDate: "2099-01-01T00:00:00Z" }),
        /deletion date that far/i);
    const reserved = expectStatus(await observe(owner, hub, () => reserveSend(owner, { fileLength: 1024 }), []), 200);
    await rejected("Send reservation consumes quota", () => reserveSend(owner), /storage limit reached/);
    await rejected("Send file name mismatch", () => upload(owner, reserved, CONTENT, "different"), /name does not match/);
    const wrongId = { url: reserved.url.replace(/[^/]+$/, "f".repeat(64)) };
    await rejected("Send file id mismatch", () => upload(owner, wrongId), /file does not match/);
    expectStatus(await owner.call("GET", sendPath(reserved.sendResponse.id)), 200);
    await rejected("Send size mismatch", () => upload(owner, reserved), /size does not match/, [TYPE.sendDelete]);
    expectStatus(await owner.call("GET", sendPath(reserved.sendResponse.id)), 404);
    assert.equal(await bytes(sendKey(reserved.sendResponse)), null);
    expectStatus(await reserveSend(owner), 200);

    snapshot(t, "limits", { statuses, legacy: wire(created), storage: store?.requests.map(({ operation, status }) => [operation, status]) });
});

test("FIL-01 cipher, organization and user deletion cascades", managed, async (t) => {
    const fixture = await setup(t);
    const { owner, recorder, store, bytes } = fixture;
    const other = store ? await signUp(recorder, "unrelated-writer") : null;
    const { id } = await owner.ok("POST", "/api/ciphers", note("hard delete"));
    const hard = await attach(owner, id);
    const { cipher, purge } = await organizationCipher(owner);
    const orgFile = await attach(owner, cipher.id);
    const account = await signUp(recorder, "delete-account");
    const accountCipher = await account.ok("POST", "/api/ciphers", note("account deletion"));
    const accountFile = await attach(account, accountCipher.id);
    const accountSend = await fileSend(account);
    const hub = await owner.hub(t);
    const accountHub = await account.hub(t);
    const hardKey = attachmentKey(id, hard);
    const orgKey = attachmentKey(cipher.id, orgFile);
    const userSendKey = sendKey(accountSend);
    const userAttachmentKey = attachmentKey(accountCipher.id, accountFile);
    const start = store?.requests.length;

    const hardDelete = () => owner.call("DELETE", cipherPath(id));
    const revision = () => owner.ok("GET", "/api/accounts/revision-date");
    const before = await revision();
    const hardResult = await observe(owner, hub, () => store ? store.whilePaused("DELETE", hardKey, hardDelete, async () => {
        assert.notEqual((await owner.call("GET", cipherPath(id))).status, 200);
        assert.ok((await revision()) > before);
        // A different user can still write while the storage request is paused.
        await other.ok("POST", "/api/folders", { name: encrypted("folder during hard delete") });
        expectStatus(await other.login(), 200);
        assert.equal(await bytes(hardKey), CONTENT);
        assert.deepEqual((await hub.throughKeepAlive()).filter(event), []);
    }) : hardDelete(), [TYPE.hardDelete]);
    expectStatus(hardResult, 200);
    assert.notEqual((await owner.call("GET", cipherPath(id))).status, 200);
    assert.ok((await revision()) > before);
    assert.equal(await bytes(hardKey), null);

    const purgeResult = await observe(owner, hub, () => store ? store.whilePaused("DELETE", orgKey, purge, async () => {
        expectStatus(await getAttachment(owner, cipher.id, orgFile), 400);
        assert.equal(await bytes(orgKey), CONTENT);
    }) : purge(), [TYPE.vault]);
    expectStatus(purgeResult, 200);
    assert.notEqual((await owner.call("GET", cipherPath(cipher.id))).status, 200);
    assert.equal(await bytes(orgKey), null);

    const deleteUser = () => account.call("DELETE", "/api/accounts", { masterPasswordHash: PASSWORD_HASH });
    const userResult = store ? await store.whilePaused("DELETE", userAttachmentKey, deleteUser, async () => {
        expectStatus(await account.call("GET", "/api/accounts/profile"), 200);
        expectStatus(await account.call("GET", sendPath(accountSend.id)), 404);
        expectStatus(await getAttachment(account, accountCipher.id, accountFile), 400);
        assert.equal(await bytes(userSendKey), null);
        assert.equal(await bytes(userAttachmentKey), CONTENT);
        assert.deepEqual((await accountHub.throughKeepAlive()).filter(event), []);
    }) : await deleteUser();
    expectStatus(userResult, 200);
    const logout = await accountHub.through((frame) => event(frame)?.Type === TYPE.logout);
    assert.deepEqual(logout.flatMap((frame) => event(frame) ? [event(frame).Type] : []), [TYPE.logout]);
    expectStatus(await account.call("GET", "/api/accounts/profile"), 401);
    assert.equal(await bytes(userSendKey), null);
    assert.equal(await bytes(userAttachmentKey), null);

    snapshot(t, "cascades", {
        hardDelete: wire(hardResult), orgPurge: wire(purgeResult), userDelete: wire(userResult),
        storage: store?.requests.slice(start).map(({ operation, key, status }) => [operation, key.split("/")[0], status]),
    });
});

test("DB-04 organization purge releases member locks before S3 deletion", {
    skip: managed.skip || !S3 || !process.env.VW_BASELINE_DATABASE_URL?.startsWith("mysql:"),
}, async (t) => {
    const { owner, recorder, store, bytes } = await setup(t);
    const { cipher, purge, org, collection } = await organizationCipher(owner);
    const member = await signUp(recorder, "purge-member");
    await joinOrganization(owner, org.id, [collection.id], [member]);
    const attachment = await attach(owner, cipher.id);
    const key = attachmentKey(cipher.id, attachment);
    const previousRevision = await member.ok("GET", "/api/accounts/revision-date");
    let traffic;
    try {
        const response = await store.whilePaused("DELETE", key, purge, async () => {
            const start = performance.now();
            let loginMs, folderMs;
            traffic = Promise.all([
                member.login().then((response) => {
                    expectStatus(response, 200);
                    loginMs = Math.round(performance.now() - start);
                }),
                member.ok("POST", "/api/folders", { name: encrypted("folder during organization purge") })
                    .then(() => { folderMs = Math.round(performance.now() - start); }),
            ]);
            let done = false;
            const completed = traffic.then(() => { done = true; });
            try {
                await Promise.race([completed, until("member login and folder create finish while S3 is paused", () => done, 2_500)]);
            } finally {
                t.diagnostic(`paused purge: login ${loginMs ?? ">2500"} ms, folder ${folderMs ?? ">2500"} ms`);
            }
            assert.ok((await member.ok("GET", "/api/accounts/revision-date")) > previousRevision);
            assert.equal(await bytes(key), CONTENT);
        });
        expectStatus(response, 200);
        assert.equal(await bytes(key), null);
    } finally {
        await traffic;
    }
});

async function denyPermissions(path, mode, action) {
    const previous = (await stat(path)).mode & 0o777;
    await chmod(path, mode);
    try {
        return await action();
    } finally {
        await chmod(path, previous);
    }
}

test("FIL-01 storage faults leave reservations or orphaned objects", {
    skip: managed.skip || (!S3 && process.getuid?.() === 0 && "filesystem permission faults need an unprivileged process"),
}, async (t) => {
    const fixture = await setup(t);
    const { owner, recorder, store, root, bytes } = fixture;
    const { id } = await owner.ok("POST", "/api/ciphers", note("attachment faults"));
    const existing = await attach(owner, id);
    const send = await fileSend(owner);
    const { cipher: orgCipher, purge } = await organizationCipher(owner);
    const orgFile = await attach(owner, orgCipher.id);
    const hub = await owner.hub(t);
    const outcomes = {};
    const fault = (method, key, status, action, directory = key.slice(0, key.lastIndexOf("/"))) => store
        ? store.fail(method, key, status, action)
        : denyPermissions(join(root, method === "GET" ? key : directory), method === "GET" ? 0o000 : 0o500, action);

    const reserved = expectStatus(await observe(owner, hub, () => reserve(owner, id, CONTENT.length + 1), [TYPE.cipher]), 200);
    const key = attachmentKey(id, reserved);
    const failedPut = await observe(owner, hub, () => fault("PUT", key, 403, () => upload(owner, reserved)), []);
    assert.equal(expectStatus(await getAttachment(owner, id, reserved), 200).size, String(CONTENT.length));
    assert.equal(await bytes(key), null);
    outcomes.adjustedUpload = wire(failedPut);

    const legacyPrefix = `attachments/${id}/`;
    const failedLegacy = await observe(owner, hub, () =>
        fault("PUT", legacyPrefix, 500, () => legacy(owner, id), legacyPrefix), []);
    const legacyRow = files(await owner.ok("GET", cipherPath(id))).find(({ id }) =>
        id !== existing.attachmentId && id !== reserved.attachmentId);
    assert.ok(legacyRow, "legacy PUT failure leaves a row");
    assert.equal(await bytes(legacyPrefix + legacyRow.id), null);
    outcomes.legacyUpload = wire(failedLegacy);

    const sendRecord = expectStatus(await observe(owner, hub, () => reserveSend(owner), []), 200);
    const sendRow = sendRecord.sendResponse;
    if (!store) await mkdir(join(root, "sends", sendRow.id));
    const sendPut = await observe(owner, hub, () => fault("PUT", sendKey(sendRow), 500, () => upload(owner, sendRecord)), []);
    expectStatus(await owner.call("GET", sendPath(sendRow.id)), 200);
    assert.equal(await bytes(sendKey(sendRow)), null);
    outcomes.sendUpload = wire(sendPut);
    expectStatus(await observe(owner, hub, () => upload(owner, sendRecord), [TYPE.sendCreate]), 200);

    const attachmentGrant = expectStatus(await getAttachment(owner, id, existing), 200);
    const token = expectStatus(await accessToken(recorder, send), 200).access_token;
    const attachmentGet = await fault("GET", attachmentKey(id, existing), 403, () => download(recorder, attachmentGrant.url));
    assert.equal(attachmentGet.status, store ? 403 : 404);
    outcomes.attachmentGet = wire(attachmentGet);
    const sendGrant = expectStatus(await observe(owner, hub, () => access(recorder, token, send.file.id), [TYPE.sendUpdate]), 200);
    const sendGet = await fault("GET", sendKey(send), 500, () => download(recorder, sendGrant.url));
    assert.equal(sendGet.status, store ? 500 : 404);
    assert.equal(expectStatus(await owner.call("GET", sendPath(send.id)), 200).accessCount, 1);
    outcomes.sendGet = wire(sendGet);

    const removed = await observe(owner, hub, () =>
        fault("DELETE", attachmentKey(id, existing), 403, () => deleteAttachment(owner, id, existing)), [TYPE.cipher]);
    expectStatus(removed, 400);
    assert.equal(await bytes(attachmentKey(id, existing)), CONTENT);
    expectStatus(await getAttachment(owner, id, existing), 400);
    assert.equal(expectStatus(await download(recorder, attachmentGrant.url), 200), CONTENT);
    outcomes.attachmentDelete = wire(removed);

    const { id: cascade } = await owner.ok("POST", "/api/ciphers", note("failed hard delete"));
    const cascadeFile = await attach(owner, cascade);
    assert.deepEqual((await messages(owner, hub)).map(({ Type }) => Type), [TYPE.cipherCreate, TYPE.cipher]);
    const cipherDelete = await observe(owner, hub, () => fault("DELETE", attachmentKey(cascade, cascadeFile), 500,
        () => owner.call("DELETE", cipherPath(cascade))), [TYPE.hardDelete]);
    expectStatus(cipherDelete, 400);
    expectStatus(await owner.call("GET", cipherPath(cascade)), 400);
    assert.equal(await bytes(attachmentKey(cascade, cascadeFile)), CONTENT);
    expectStatus(await observe(owner, hub, () => owner.call("DELETE", cipherPath(cascade)), []), 400);
    assert.equal(await bytes(attachmentKey(cascade, cascadeFile)), CONTENT, "retry can't find the orphan");
    outcomes.cipherDelete = wire(cipherDelete);

    const orgDelete = await observe(owner, hub, () =>
        fault("DELETE", attachmentKey(orgCipher.id, orgFile), 500, purge), [TYPE.vault]);
    expectStatus(orgDelete, 400);
    expectStatus(await getAttachment(owner, orgCipher.id, orgFile), 400);
    assert.equal(await bytes(attachmentKey(orgCipher.id, orgFile)), CONTENT);
    outcomes.orgPurge = wire(orgDelete);
    expectStatus(await observe(owner, hub, purge, [TYPE.vault]), 200);
    assert.equal(await bytes(attachmentKey(orgCipher.id, orgFile)), CONTENT, "retry cannot find the orphan");

    const failedSendObjectDelete = await observe(owner, hub, () => fault("DELETE", sendKey(send), 403,
        () => owner.call("DELETE", sendPath(send.id))), [TYPE.sendDelete]);
    expectStatus(failedSendObjectDelete, 400);
    expectStatus(await owner.call("GET", sendPath(send.id)), 404);
    assert.equal(await bytes(sendKey(send)), CONTENT);
    assert.equal(expectStatus(await download(recorder, sendGrant.url), 200), CONTENT);
    outcomes.sendDelete = wire(failedSendObjectDelete);

    const account = await signUp(recorder, "partial-account-delete");
    const accountSend = await fileSend(account);
    const accountCipher = await account.ok("POST", "/api/ciphers", note("failed account deletion"));
    const accountFile = await attach(account, accountCipher.id);
    const accountHub = await account.hub(t);
    const accountKey = attachmentKey(accountCipher.id, accountFile);
    const deleteUser = () => account.call("DELETE", "/api/accounts", { masterPasswordHash: PASSWORD_HASH });
    const userResult = await observe(account, accountHub, () => fault("DELETE", accountKey, 403, deleteUser), []);
    expectStatus(userResult, 400);
    expectStatus(await account.call("GET", "/api/accounts/profile"), 200);
    expectStatus(await account.call("GET", sendPath(accountSend.id)), 404);
    expectStatus(await account.call("GET", cipherPath(accountCipher.id)), 400);
    assert.equal(await bytes(sendKey(accountSend)), null);
    assert.equal(await bytes(accountKey), CONTENT);
    expectStatus(await deleteUser(), 200);
    assert.equal(await bytes(accountKey), CONTENT, "retrying account deletion can't find the orphan");
    outcomes.userDelete = wire(userResult);

    for (const stage of ["adjustedUpload", "legacyUpload", "sendUpload"]) assert.equal(outcomes[stage].status, 400);
    snapshot(t, "storage-failures", outcomes);
});

async function database(t, path) {
    const { DatabaseSync } = await import("node:sqlite");
    const db = new DatabaseSync(path, { timeout: 1000 });
    t.after(() => db.close());
    return db;
}

test("FIL-01 rollback and SQL failure after byte deletion", sqlite, async (t) => {
    const fixture = await setup(t);
    const { owner, recorder, bytes } = fixture;
    const send = await fileSend(owner);
    const { cipher, purge } = await organizationCipher(owner);
    const attachment = await attach(owner, cipher.id);
    const hub = await owner.hub(t);
    const token = expectStatus(await accessToken(recorder, send), 200).access_token;
    const sendGrant = expectStatus(await observe(owner, hub, () => access(recorder, token, send.file.id), [TYPE.sendUpdate]), 200);
    const attachmentGrant = expectStatus(await getAttachment(owner, cipher.id, attachment), 200);
    const db = await database(t, fixture.db);

    db.exec("CREATE TRIGGER fail_send BEFORE DELETE ON sends BEGIN SELECT RAISE(ABORT, 'FIL-01 SQL fault'); END");
    const sendResult = await observe(owner, hub, () => owner.call("DELETE", sendPath(send.id)), []);
    expectStatus(sendResult, 503);
    expectStatus(await owner.call("GET", sendPath(send.id)), 200);
    assert.equal(await bytes(sendKey(send)), CONTENT, "Send rollback preserves bytes");
    expectStatus(await download(recorder, sendGrant.url), 200);
    db.exec("DROP TRIGGER fail_send");
    expectStatus(await observe(owner, hub, () => owner.call("DELETE", sendPath(send.id)), [TYPE.sendDelete]), 200);

    db.exec("CREATE TRIGGER fail_cipher BEFORE DELETE ON ciphers BEGIN SELECT RAISE(ABORT, 'FIL-01 SQL fault'); END");
    const orgResult = await observe(owner, hub, purge, []);
    expectStatus(orgResult, 503);
    expectStatus(await getAttachment(owner, cipher.id, attachment), 200);
    assert.equal(await bytes(attachmentKey(cipher.id, attachment)), CONTENT, "purge rollback preserves the bytes");
    expectStatus(await download(recorder, attachmentGrant.url), 200);
    db.exec("DROP TRIGGER fail_cipher");
    expectStatus(await observe(owner, hub, purge, [TYPE.vault]), 200);
    snapshot(t, "sql-failures", { sendDelete: wire(sendResult), orgPurge: wire(orgResult) });
});

test("FIL-01 scheduled purge of file Sends and trashed attachments", sqlite, async (t) => {
    const fixture = await setup(t, { jobs: true });
    const { owner, store, bytes, server } = fixture;
    const due = await fileSend(owner);
    const expirationOnly = await fileSend(owner, { expirationDate: PAST });
    const orphanSend = store && await fileSend(owner);
    const { id } = await owner.ok("POST", "/api/ciphers", note("trashed file"));
    const file = await attach(owner, id);
    const reserved = expectStatus(await reserve(owner, id), 200);
    expectStatus(await owner.call("PUT", `${cipherPath(id)}/delete`), 200);
    const orphanCipher = store && await owner.ok("POST", "/api/ciphers", note("trash delete fault"));
    const orphanFile = store && await attach(owner, orphanCipher.id);
    if (store) expectStatus(await owner.call("PUT", `${cipherPath(orphanCipher.id)}/delete`), 200);
    const hub = await owner.hub(t);
    assert.equal(await bytes(attachmentKey(id, file)), CONTENT, "soft deletion keeps the object");
    expectStatus(await getAttachment(owner, id, reserved), 200);
    const db = await database(t, fixture.db);
    const backdate = db.prepare("UPDATE sends SET deletion_date = '2000-01-01 00:00:00' WHERE uuid = ?");
    const backdateTrash = db.prepare("UPDATE ciphers SET deleted_at = '2000-01-01 00:00:00' WHERE uuid = ?");
    backdateTrash.run(id);
    const findSend = db.prepare("SELECT 1 FROM sends WHERE uuid = ?");
    const findCipher = db.prepare("SELECT 1 FROM ciphers WHERE uuid = ?");
    const dueSend = async () => {
        backdate.run(due.id);
        await until("the scheduler deletes the due Send", () => !findSend.get(due.id));
        await until("the scheduler removes the due Send bytes", async () => (await bytes(sendKey(due))) === null);
    };
    if (store) {
        await store.whilePaused("DELETE", sendKey(due), dueSend, async () => {
            expectStatus(await owner.call("GET", sendPath(due.id)), 404);
            assert.equal(await bytes(sendKey(due)), CONTENT);
        });
        await store.fail("DELETE", sendKey(orphanSend), 403, async () => {
            backdate.run(orphanSend.id);
            await until("the scheduler removes the Send despite the object delete failure", () => !findSend.get(orphanSend.id));
            await until("the scheduler attempts the failing object deletion", () => store.requests.some(({ operation, key, status }) =>
                operation === "DELETE" && key === sendKey(orphanSend) && status === 403));
        });
        await store.fail("DELETE", attachmentKey(orphanCipher.id, orphanFile), 500, async () => {
            backdateTrash.run(orphanCipher.id);
            await until("the trash purge attempts object deletion", () => store.requests.some(({ key, status }) =>
                key === attachmentKey(orphanCipher.id, orphanFile) && status === 500));
            assert.equal(findCipher.get(orphanCipher.id), undefined);
        });
        assert.equal(await bytes(sendKey(orphanSend)), CONTENT);
        assert.equal(await bytes(attachmentKey(orphanCipher.id, orphanFile)), CONTENT);
    } else {
        await dueSend();
    }

    await until("the scheduler deletes the old trash", () => !findCipher.get(id));
    assert.equal(await bytes(sendKey(due)), null);
    await until("the scheduler deletes the trash attachment bytes", async () => (await bytes(attachmentKey(id, file))) === null);
    assert.equal(await bytes(attachmentKey(id, reserved)), null);
    expectStatus(await owner.call("GET", sendPath(expirationOnly.id)), 200);
    assert.equal(await bytes(sendKey(expirationOnly)), CONTENT);
    assert.match(server.log, /Purging sends/);
    assert.match(server.log, /Purging trashed ciphers/);
    assert.deepEqual(await messages(owner, hub), []);
});

test("DB-06 bulk byte cleanup continues and preserves deletion events and sync hints", {
    skip: sqlite.skip || !S3,
}, async (t) => {
    const fixture = await setup(t, { events: true });
    const { owner, store, bytes } = fixture;
    const { cipher, org, collection } = await organizationCipher(owner);
    const db = await database(t, fixture.db);
    const hub = await owner.hub(t);
    await messages(owner, hub);
    const makePair = async (first) => {
        const pair = [first ?? await owner.ok("POST", "/api/ciphers/create", {
            cipher: note("delete one", { organizationId: org.id }), collectionIds: [collection.id],
        }), await owner.ok("POST", "/api/ciphers/create", {
            cipher: note("delete two", { organizationId: org.id }), collectionIds: [collection.id],
        })];
        pair.sort((a, b) => a.id.localeCompare(b.id));
        for (const item of pair) item.attachment = await attach(owner, item.id);
        await messages(owner, hub);
        return pair;
    };
    const countEvents = (pair) => pair.map((item) => db.prepare(
        "SELECT count(*) AS n FROM event WHERE event_type = 1102 AND cipher_uuid = ?").get(item.id).n);
    const control = await makePair(cipher);
    expectStatus(await observe(owner, hub, () => owner.call("DELETE", "/api/ciphers", {
        ids: control.map((c) => c.id),
    }), [TYPE.ciphers]), 200);
    assert.deepEqual(countEvents(control), [1, 1], "positive control records both deletion events");
    for (const item of control) assert.equal(await bytes(attachmentKey(item.id, item.attachment)), null);
    const faulted = await makePair();
    const firstKey = attachmentKey(faulted[0].id, faulted[0].attachment);
    const secondKey = attachmentKey(faulted[1].id, faulted[1].attachment);
    const response = await observe(owner, hub, () => store.fail("DELETE", firstKey, 403, () =>
        owner.call("DELETE", "/api/ciphers", { ids: faulted.map((c) => c.id) })), [TYPE.ciphers]);
    expectStatus(response, 400);
    assert.deepEqual(countEvents(faulted), [1, 1], "cleanup failure cannot suppress committed events");
    for (const item of faulted) expectStatus(await owner.call("GET", cipherPath(item.id)), 400);
    assert.equal(await bytes(firstKey), CONTENT);
    assert.equal(await bytes(secondKey), null, "later files are still removed");
    const send = await fileSend(owner);
    await messages(owner, hub);
    expectStatus(await observe(owner, hub, () => store.fail("DELETE", sendKey(send), 403,
        () => owner.call("DELETE", sendPath(send.id))), [TYPE.sendDelete]), 400);
    assert.equal(db.prepare("SELECT count(*) AS n FROM event WHERE event_type = 2509 AND send_uuid = ? AND org_uuid = ?").get(send.id, org.id).n, 1);
    expectStatus(await owner.call("GET", sendPath(send.id)), 404);
});
