// FIL-02: checks an S3-compatible store for what Vaultwarden needs of it, without Vaultwarden. Run it against the store
// of a deployment, from the network of its clients. See docs/ha/FIL-02-shared-storage.md#qualify-the-store-of-a-deployment.
//
//   ATTACHMENTS_FOLDER='s3://bucket/prefix?region=…' [VW_DOMAIN=https://vault.example] node qualify-object-store.mjs
//
// It writes below a folder of its own, which it empties again. Exits with 1 if a check fails.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { resolve } from "node:path";
import { ObjectStore } from "./object-store.mjs";

const MIB = 1024 * 1024;
const ONCE = { "if-none-match": "*" };
const REFUSED = [409, 412];
const tally = (items) => Object.fromEntries(Object.entries(Object.groupBy(items, String)).map(([name, all]) => [name, all.length]));
const rounds = (n, run) => Promise.all(Array.from({ length: n }, (_, i) => run(i)));
const pause = (ms) => new Promise((done) => setTimeout(done, ms));

export async function qualify(folder, { domain, only, report = () => {} } = {}) {
    const store = new ObjectStore(folder);
    const root = `fil-02-${randomUUID()}`;
    const results = [];
    const check = async (name, run) => {
        if (only && !only.includes(name)) return;
        let result;
        try {
            result = { name, result: "pass", observed: await run(`${root}/${name}`) };
        } catch (error) {
            result = { name, result: "FAIL", observed: error.message.split("\n").slice(0, 6).join(" ") };
        }
        results.push(result);
        report(result);
    };
    const status = async (link, options) => {
        const response = await fetch(link, { redirect: "manual", signal: AbortSignal.timeout(30_000), ...options });
        await response.arrayBuffer();
        return response.status;
    };
    const holds = async (key, bytes, message) => {
        const found = await store.get(key);
        assert.ok(bytes ? found?.equals(Buffer.from(bytes)) : found === undefined, `${message}: found ${found ? `${found.length} bytes` : "nothing"}`);
    };

    await check("read-after-write", async (key) => {
        await rounds(20, async (i) => {
            const item = `${key}/${i}.`;
            await holds(item, undefined, "before the write");
            await store.put(item, `first ${i}`);
            await holds(item, `first ${i}`, "after the write");
            await store.put(item, `second ${i}`);
            await holds(item, `second ${i}`, "after the overwrite");
            assert.deepEqual(await store.list(item), [item], "listed after the write");
            await store.delete(item);
            await holds(item, undefined, "after the deletion");
            assert.equal((await store.request("HEAD", item)).status, 404, "HEAD after the deletion");
            assert.deepEqual(await store.list(item), [], "listed after the deletion");
        });
        return "20 objects: GET, HEAD and LIST agree with each write and deletion at once";
    });
    await check("storage-class", async (key) => {
        await store.expect([200], "PUT", key, { body: "class", headers: { "x-amz-storage-class": store.storageClass } });
        return store.storageClass;
    });
    await check("conditional-put", async (key) => {
        const first = await store.request("PUT", key, { body: "first", headers: ONCE });
        const second = await store.request("PUT", key, { body: "second", headers: ONCE });
        assert.deepEqual([first.status, second.status], [200, 412]);
        await holds(key, "first", "after the refused write");
        return `200, then ${second.status} ${second.code}`;
    });
    await check("conditional-put-race", async (key) => tally((await rounds(10, async (i) => {
        const item = `${key}/${i}`;
        const bodies = ["a", "b", "c", "d"].map((letter) => letter.repeat(64 * 1024));
        const answers = await Promise.all(bodies.map((body) => store.request("PUT", item, { body, headers: ONCE })));
        const accepted = bodies.filter((_, n) => answers[n].status === 200);
        assert.equal(accepted.length, 1, `${accepted.length} of 4 simultaneous writes were accepted`);
        assert.ok(answers.every((answer) => answer.status === 200 || REFUSED.includes(answer.status)), `${answers.map((answer) => answer.status)}`);
        await holds(item, accepted[0], "the accepted write is stored");
        return answers.map((answer) => answer.status);
    })).flat()));
    await check("multipart", async (key) => {
        const parts = [Buffer.alloc(5 * MIB, "a"), Buffer.alloc(MIB, "b")];
        const upload = await store.multipart(key, parts);
        await holds(key, undefined, "an incomplete upload is no object");
        const wrong = await upload.complete({ etags: upload.tags.toReversed() });
        const reversed = await upload.complete({ order: [1, 0] });
        assert.deepEqual([wrong.status, reversed.status], [400, 400], "a wrong part ETag and a wrong order are refused");
        await holds(key, undefined, "a refused completion stores nothing");
        assert.equal((await upload.complete()).status, 200);
        await holds(key, Buffer.concat(parts), "the parts in order");
        const abandoned = await store.multipart(`${key}-abandoned`, [Buffer.from("part")]);
        const listed = await store.uploads(`${key}-abandoned`);
        assert.ok([200, 204].includes((await abandoned.abort()).status), "an upload can be aborted");
        return { wrongETag: wrong.code, wrongOrder: reversed.code, incompleteUploadsListed: listed.length };
    });
    await check("conditional-multipart-race", async (key) => tally((await rounds(5, async (i) => {
        const item = `${key}/${i}`;
        const uploads = await Promise.all(["a", "b"].map((letter) => store.multipart(item, [Buffer.from(letter)])));
        const answers = await Promise.all(uploads.map((upload) => upload.complete({ headers: ONCE })));
        assert.equal(answers.filter((answer) => answer.status === 200).length, 1, `completions answered ${answers.map((answer) => answer.status)}`);
        await holds(item, answers[0].status === 200 ? "a" : "b", "the accepted upload is stored");
        const late = await store.multipart(item, [Buffer.from("late")]);
        answers.push(await late.complete({ headers: ONCE }));
        assert.ok(REFUSED.includes(answers[2].status), `completing over an object answered ${answers[2].status}`);
        await Promise.all([...uploads, late].map((upload) => upload.abort()));
        return answers.map((answer) => answer.status);
    })).flat()));
    // A store may refuse the write with 409, or let it in after the deletion. It may not acknowledge what it doesn't keep.
    const during = {
        "conditional-put-during-delete": async (item) => () => store.request("PUT", item, { body: "new".repeat(50_000), headers: ONCE }),
        "conditional-multipart-during-delete": async (item) => {
            const upload = await store.multipart(item, [Buffer.from("new".repeat(50_000))]);
            return async () => {
                const answer = await upload.complete({ headers: ONCE });
                if (answer.status !== 200) await upload.abort();
                return answer;
            };
        },
    };
    for (const [name, prepare] of Object.entries(during)) {
        await check(name, async (key) => tally(await rounds(30, async (i) => {
            const item = `${key}/${i}`;
            await store.put(item, "old");
            const write = await prepare(item);
            const [answer] = await Promise.all([pause(i % 3).then(write), pause(i % 5).then(() => store.delete(item))]);
            assert.ok([200, ...REFUSED].includes(answer.status), `answered ${answer.status} ${answer.code}`);
            await holds(item, answer.status === 200 ? "new".repeat(50_000) : undefined, `after ${answer.status}`);
            return answer.status;
        })));
    }
    await check("signatures", async (key) => {
        await store.put(key, "signed");
        const link = store.presign(key, 60);
        assert.equal(await status(link), 200);
        const attempts = {
            otherObject: link.replace(key, `${key}-other`),
            longerLifetime: link.replace("X-Amz-Expires=60", "X-Amz-Expires=600"),
            otherSignature: link.replace(/Signature=(.)/, (_, c) => `Signature=${c === "0" ? "1" : "0"}`),
            unsigned: store.url(key).href,
        };
        const observed = Object.fromEntries(await Promise.all(Object.entries(attempts).map(async ([name, url]) => [name, await status(url)])));
        observed.wrongSecret = (await store.request("GET", key, { secret: "wrong" })).status;
        for (const [name, code] of Object.entries(observed)) assert.ok([400, 401, 403].includes(code), `${name} answered ${code}`);
        return observed;
    });
    // 60 seconds for an attachment and 300 for a Send, by the clock of the store. The links are dated back instead of waiting.
    await check("lifetimes", async (key) => {
        await store.put(key, "expires");
        const observed = {};
        for (const seconds of [60, 300]) {
            const aged = (age) => status(store.presign(key, seconds, Date.now() - age * 1000));
            observed[seconds] = { [`after ${seconds - 10} s`]: await aged(seconds - 10), [`after ${seconds + 2} s`]: await aged(seconds + 2) };
            assert.deepEqual(Object.values(observed[seconds]), [200, 403]);
        }
        const link = store.presign(key, 4);
        assert.equal(await status(link), 200);
        await pause(6_000);
        assert.equal(await status(link), 403, "a link of 4 seconds, 6 seconds later");
        return observed;
    });

    // What only holds for the deployment: run it from where the clients are.
    if (domain) {
        const { origin } = new URL(domain);
        await check("https-endpoint", async (key) => {
            await store.put(key, "https");
            assert.match(store.endpoint, /^https:/, "browsers and ALLOWED_CONNECT_SRC need https");
            assert.equal(await status(store.presign(key, 60)), 200);
            return new URL(store.presign(key, 60)).origin;
        });
        await check("bucket-cors", async (key) => {
            await store.put(key, "cors");
            const response = await fetch(store.presign(key, 60), { headers: { Origin: origin } });
            await response.arrayBuffer();
            const allowed = response.headers.get("access-control-allow-origin");
            assert.ok(["*", origin].includes(allowed), `Access-Control-Allow-Origin is ${allowed}, for ${origin}`);
            return allowed;
        });
        await check("web-vault-csp", async () => {
            const response = await fetch(`${domain.replace(/\/$/, "")}/`, { signal: AbortSignal.timeout(30_000) });
            await response.arrayBuffer();
            const allowed = /connect-src ([^;]*)/.exec(response.headers.get("content-security-policy") ?? "")?.[1].split(/\s+/) ?? [];
            const { origin: target } = store.url("x");
            assert.ok(allowed.some((source) => source.replace(/\/$/, "") === target), `connect-src doesn't name ${target}. Set ALLOWED_CONNECT_SRC`);
            return target;
        });
    }
    await store.clear(root);
    return results;
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
    const folder = process.env.ATTACHMENTS_FOLDER;
    if (!folder) {
        console.error("Set ATTACHMENTS_FOLDER to the s3:// folder that the replicas use.");
        process.exit(2);
    }
    const domain = process.env.VW_DOMAIN;
    const results = await qualify(folder, { domain, report: (result) => console.log(JSON.stringify(result)) });
    const failed = results.filter(({ result }) => result === "FAIL");
    console.log(`Store: ${failed.length ? `FAILED ${failed.map(({ name }) => name).join(", ")}` : "passed"}.${domain ? "" : " Deployment checks NOT RUN, set VW_DOMAIN."}`);
    process.exitCode = failed.length ? 1 : 0;
}
