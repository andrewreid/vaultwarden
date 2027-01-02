// The drills of file-recovery.mjs for the check of the file storage that a server in HA mode makes when it starts. Each
// server here has storage of its own, on the database of the two replicas.
// See docs/ha/FIL-03-upload-delete-recovery.md#startup-check.
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { Recorder, Server, encrypted, until } from "../standalone-baseline/lib.mjs";
import { s3Stub } from "./stubs.mjs";

const S3 = process.env.VW_FAULT_STORAGE === "s3";
const WRITES = ["PUT", "INITIATE", "PART", "COMPLETE"];
const REPLACED = "a second write replaced an existing object";
const REFUSED = "the check object could not be written, read back or deleted (permissions or configuration)";

// `prepared` are an account and its reservations, which nothing else uses
export async function startupDrills(t, { root, release, prepared, settings, unavailable, fill, upload }) {
    const { owner, attachment, send } = prepared;
    const passed = (setting) => `File storage check passed for ${setting}`;
    const failed = (setting, reason) => `File storage check failed for ${setting}: ${reason}. High-availability mode needs storage that`;

    async function storage(name) {
        if (S3) {
            const store = await s3Stub();
            t.after(() => store.close());
            return { store, folder: (path) => store.folder(path), left: () => [...store.objects.keys(), ...[...store.uploads.values()].map(({ key }) => key)] };
        }
        for (const path of ["attachments", "sends"]) mkdirSync(join(root, name, path), { recursive: true });
        const files = (path) => existsSync(path) ? readdirSync(path) : [];
        return { folder: (path) => join(root, name, path),
            left: () => ["attachments", "sends"].flatMap((path) => [".probe", ".incomplete"].flatMap((below) => files(join(root, name, path, below)))) };
    }
    function policy(name, { folder }) {
        const content = JSON.stringify({ ...JSON.parse(release), attachments_folder: folder("attachments"), sends_folder: folder("sends") });
        return settings(name, `${name}.json`, content);
    }
    async function start(name, files, onCreated = () => {}) {
        return Server.start(policy(name, files), (server) => {
            t.after(() => server.stop());
            onCreated(server);
        });
    }
    // Returns the server, which has exited by itself
    async function refusedStart(name, files) {
        let server;
        await assert.rejects(start(name, files, (created) => (server = created)), /The server exited/);
        assert.equal(server.exitCode, 12, server.log);
        return server;
    }
    function device(server) {
        const own = new Recorder(server).device(owner.account, "startup");
        own.token = owner.token;
        return own;
    }

    await t.test("storage that replaces nothing, for two replicas at once", async () => {
        const files = await storage("capable");
        const servers = await Promise.all(["c1", "c2"].map((name) => start(name, files)));
        for (const { log } of servers) {
            for (const setting of ["ATTACHMENTS_FOLDER", "SENDS_FOLDER"]) assert.ok(log.includes(passed(setting)), log);
            assert.ok(log.includes("File cleanup assumes that every server of this deployment runs this version or a newer one"));
            assert.equal(log.includes("ATTACHMENTS_FOLDER and SENDS_FOLDER are local directories."), !S3);
        }
        assert.deepEqual(files.left(), []);
        if (!S3) return;
        // The condition is on both ways to write, and all keys are different
        for (const operation of ["PUT", "COMPLETE"]) {
            const writes = files.store.submissions.filter((item) => item.operation === operation);
            assert.equal(writes.length, 2 * 2 * 2);
            assert.ok(writes.every(({ condition }) => condition === "*"));
            assert.equal(new Set(writes.map(({ key }) => key)).size, 2 * 2);
        }
    });

    await t.test("storage that isn't capable", { skip: !S3 && process.getuid?.() === 0 && "folder permissions don't stop root" }, async () => {
        const inFolder = (folder, operation, outcome = "denied") => (asked, key) => asked === operation && key.startsWith(folder) ? outcome : undefined;
        const cases = S3 ? [
            ["ignored", { mode: "unconditional" }, "ATTACHMENTS_FOLDER", REPLACED],
            ["completion", { mode: "unconditional-complete" }, "ATTACHMENTS_FOLDER", "a second multipart completion replaced an existing object"],
            ["replaced", { mode: "replace" }, "ATTACHMENTS_FOLDER", REPLACED],
            ["write", { refuse: inFolder("attachments", "PUT") }, "ATTACHMENTS_FOLDER", REFUSED],
            ["condition", { refuse: inFolder("attachments", "PUT", "unsupported") }, "ATTACHMENTS_FOLDER", REFUSED],
            ["sends", { refuse: inFolder("sends", "PUT") }, "SENDS_FOLDER", REFUSED],
            ["delete", { refuse: inFolder("attachments", "DELETE") }, "ATTACHMENTS_FOLDER", REFUSED, 1],
            ["abort", { refuse: inFolder("attachments", "ABORT") }, "ATTACHMENTS_FOLDER", REFUSED, 1],
        ] : [["attachments", {}, "ATTACHMENTS_FOLDER", REFUSED], ["sends", {}, "SENDS_FOLDER", REFUSED]];
        await Promise.all(cases.map(async ([name, fault, setting, reason, left = 0]) => {
            const files = await storage(`incapable-${name}`);
            if (S3) Object.assign(files.store, fault);
            else chmodSync(files.folder(name), 0o500);
            try {
                const { log } = await refusedStart(`incapable-${name}`, files);
                assert.ok(log.includes(failed(setting, reason)), log);
                assert.ok(!log.includes("Rocket has launched"));
                const line = log.split("\n").find((text) => text.includes("File storage check failed"));
                assert.ok(![files.folder("attachments").split("?")[0], "127.0.0.1", "AccessDenied"].some((text) => line.includes(text)), line);
                assert.equal(files.left().length, left, `${files.left()}`);
            } finally {
                if (!S3) chmodSync(files.folder(name), 0o700);
            }
        }));
    });

    await t.test("killed during the check", { skip: !S3 && "a local check is over at once" }, async () => {
        for (const operation of ["PUT", "COMPLETE"]) {
            const files = await storage("killed");
            const gate = files.store.hold(operation, "attachments/.probe/");
            let server;
            const starting = start("killed", files, (created) => (server = created)).catch(() => undefined);
            await gate.arrived();
            await server.terminate("SIGKILL");
            await starting;
            assert.ok(files.left().every((key) => key.startsWith("attachments/.probe/")));
            assert.equal(files.left().length, operation === "PUT" ? 0 : 1);
            // A write that arrives after the next start has checked is for a key of its own
            const again = await start("killed", files);
            gate.release();
            await until("the store has handled the late request", () => gate.item.status);
            assert.ok(again.log.includes(passed("SENDS_FOLDER")));
            const [left, ...others] = files.left();
            assert.deepEqual(others, []);
            assert.match(left, /^attachments\/\.probe\/[\w-]+\/(put|multipart)$/);
            const answers = [1, 2].map(() => files.store.store.request("DELETE", left));
            assert.deepEqual((await Promise.all(answers)).map(({ status }) => status), [204, 204]);
            assert.deepEqual(files.left(), []);
        }
    });

    await t.test("an outage, after which the storage is capable or isn't", { skip: !S3 && "a local folder has no outage to inject" }, async () => {
        const reservations = (own) => [
            own.call("POST", `/api/ciphers/${attachment.parent}/attachment/v2`, { key: encrypted("file key"), fileName: encrypted("file name"), fileSize: 1 }),
            own.call("POST", "/api/sends/file/v2", { type: 1, authType: 2, key: encrypted("key"), name: encrypted("Send"), file: { fileName: encrypted("file name") },
                fileLength: 1, deletionDate: own.recorder.inOneWeek.toISOString(), disabled: false }),
        ];
        const uploads = (own) => [attachment, send].map((target) => upload(own, target, fill("s")));
        const expectGated = async (own) => {
            for (const answer of await Promise.all([...reservations(own), ...uploads(own)])) unavailable(answer, "during the outage");
        };
        const warnings = ({ log }, setting) => log.split(`File storage for ${setting} could not be checked, it is temporarily unavailable. ` +
            "For S3 the credentials can also be missing").length - 1;
        const files = { returns: await storage("returns"), late: await storage("late") };
        const servers = {};
        await Promise.all(Object.entries(files).map(async ([name, { store }]) => {
            // A 409 or a 500 isn't an answer to the question, whatever its code is
            const [attachments, sends] = name === "late" ? ["undecided", "contended"] : ["no bucket, 500", "error"];
            store.refuse = (operation, key) => !WRITES.includes(operation) ? undefined : key.startsWith("attachments/") ? attachments : sends;
            servers[name] = await start(name, files[name]);
            for (const setting of ["ATTACHMENTS_FOLDER", "SENDS_FOLDER"]) assert.equal(warnings(servers[name], setting), 1, servers[name].log);
            await expectGated(device(servers[name]));
        }));

        // Downloads and deletions need the storage only
        const own = device(servers.returns);
        const { store } = files.returns;
        store.objects.set(attachment.key, fill("o"));
        const { url } = await own.ok("GET", attachment.path);
        const download = await fetch(url);
        assert.deepEqual([download.status, Buffer.from(await download.arrayBuffer())], [200, fill("o")]);

        store.refuse = undefined;
        // One of its folders stays unavailable
        Object.assign(files.late.store, { refuse: (operation, key) => WRITES.includes(operation) && key.startsWith("attachments/") ? "undecided" : undefined,
            mode: "unconditional" });
        await Promise.all([
            (async () => {
                await until("the check passes by itself", () => servers.returns.log.includes(passed("SENDS_FOLDER")), 25_000);
                assert.equal((await upload(own, send, fill("s"))).status, 200);
                assert.deepEqual(store.objects.get(send.key), fill("s"));
                for (const target of [attachment, send]) {
                    const other = { ...target };
                    assert.equal((await own.call("DELETE", other.path)).status, 200);
                }
                assert.deepEqual(files.returns.left(), []);
            })(),
            (async () => {
                const { late } = servers;
                await until("the check fails", () => late.log.includes(failed("SENDS_FOLDER", REPLACED)), 25_000);
                assert.ok(late.log.includes("Uploads stay unavailable, and the next start will fail."));
                assert.equal(warnings(late, "ATTACHMENTS_FOLDER"), 2, "each check that fails to decide is logged");
                assert.ok(late.pid, "the server keeps running");
            })(),
        ]);
        await assert.rejects(servers.late.restart(policy("late", files.late)), /The server exited/);
        assert.equal(servers.late.exitCode, 12);
    });
}
