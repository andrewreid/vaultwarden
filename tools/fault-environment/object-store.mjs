// A small S3 client, to look at a store from outside the replicas. The S3 stub verifies signatures with the same code,
// so an independent server that accepts this client also confirms what the stub checks.
import { createHash, createHmac } from "node:crypto";

const digest = (data) => createHash("sha256").update(data).digest("hex");
const hmac = (key, data) => createHmac("sha256", key).update(data).digest();
export const sha256 = digest;

// AWS Signature Version 4 of a request. `search` is the raw query, and `headers` maps lower-case names to values.
// https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html and sigv4-query-string-auth.html
export function signature({ method, path, search, headers, signedHeaders, payload, time, region, secret }) {
    // Whatever the client left unencoded, such as the slashes of a prefix, is encoded in what it signs.
    const encode = (part) => encodeURIComponent(decodeURIComponent(part)).replace(/[!'()*]/g, (c) => `%${c.charCodeAt().toString(16).toUpperCase()}`);
    const query = search.split("&").filter((pair) => pair && !pair.startsWith("X-Amz-Signature=")).map((pair) => {
        const [name] = pair.split("=", 1);
        return `${encode(name)}=${encode(pair.slice(name.length + 1))}`;
    }).sort().join("&");
    const canonicalHeaders = signedHeaders.split(";").map((name) => `${name}:${headers[name]?.trim()}\n`).join("");
    const canonical = [method, path, query, canonicalHeaders, signedHeaders, payload].join("\n");
    const day = time.slice(0, 8);
    const toSign = ["AWS4-HMAC-SHA256", time, `${day}/${region}/s3/aws4_request`, digest(canonical)].join("\n");
    return hmac([day, region, "s3", "aws4_request"].reduce(hmac, `AWS4${secret}`), toSign).toString("hex");
}

const amzDate = (ms) => new Date(ms).toISOString().replace(/[-:]|\.\d+/g, "");
// When a presigned link was signed, in milliseconds, and for how many seconds
export function signedLifetime(link) {
    const query = new URL(link).searchParams;
    const signedAt = Date.parse(query.get("X-Amz-Date").replace(/^(....)(..)(..)T(..)(..)(..)Z$/, "$1-$2-$3T$4:$5:$6Z"));
    const seconds = Number(query.get("X-Amz-Expires"));
    return { signedAt, seconds, expiresAt: signedAt + seconds * 1000 };
}

export class ObjectStore {
    // Everything that this run asked the store to create. The cleanup deletes only that: what a store lists can be somebody
    // else's, even for a prefix that only this run uses.
    created = { keys: new Set(), uploads: new Map() };
    stopped = false;
    #pending = new Set();

    // Takes an `s3://` folder in the form of ATTACHMENTS_FOLDER. Credentials that it leaves out come from the environment.
    constructor(folder, env = process.env) {
        const url = new URL(folder);
        if (url.protocol !== "s3:") throw new Error("Expected an s3:// folder");
        const option = (name, fallback) => url.searchParams.get(name) ?? fallback;
        this.bucket = url.hostname;
        this.prefix = url.pathname.replace(/^\/|\/$/g, "");
        this.region = option("region", env.AWS_REGION ?? "us-east-1");
        this.endpoint = option("endpoint", `https://s3.${this.region}.amazonaws.com`).replace(/\/$/, "");
        this.virtualHost = option("enable_virtual_host_style", "true") === "true";
        this.storageClass = option("default_storage_class", "INTELLIGENT_TIERING");
        this.accessKey = option("access_key_id", env.AWS_ACCESS_KEY_ID);
        this.secret = option("secret_access_key", env.AWS_SECRET_ACCESS_KEY);
        this.token = option("session_token", env.AWS_SESSION_TOKEN);
        if (!this.accessKey || !this.secret) throw new Error("No S3 credentials in the folder or the environment");
    }

    url(key = "", query = {}) {
        const url = new URL(this.endpoint);
        if (this.virtualHost) url.hostname = `${this.bucket}.${url.hostname}`;
        const path = [!this.virtualHost && this.bucket, key && this.prefix, key].filter(Boolean).join("/");
        url.pathname = `/${path}`;
        url.search = new URLSearchParams(query);
        return url;
    }

    sign(method, url, headers, payload, time) {
        return signature({ method, path: url.pathname, search: url.search.slice(1), headers, payload, time,
            signedHeaders: Object.keys(headers).sort().join(";"), region: this.region, secret: this.secret });
    }

    // The cleanup waits for it, as it can still create something.
    track(promise) {
        this.#pending.add(promise);
        const settled = () => this.#pending.delete(promise);
        promise.then(settled, settled);
        return promise;
    }

    async request(...args) {
        if (this.stopped) throw new Error("interrupted");
        return this.track(this.#send(...args));
    }

    async #send(method, key, { query, headers = {}, body = "", secret } = {}) {
        // Before the request, as it can take effect without an answer
        if (key && (method === "PUT" ? !query?.uploadId : method === "POST" && query?.uploadId)) this.created.keys.add(key);
        const url = this.url(key, query);
        const time = amzDate(Date.now());
        const signed = { ...headers, host: url.host, "x-amz-date": time, "x-amz-content-sha256": digest(body),
            ...(this.token && { "x-amz-security-token": this.token }) };
        const proof = secret ? ObjectStore.prototype.sign.call({ ...this, secret }, method, url, signed, signed["x-amz-content-sha256"], time)
            : this.sign(method, url, signed, signed["x-amz-content-sha256"], time);
        const { host: _, ...sent } = signed;
        const response = await fetch(url, { method, redirect: "manual", signal: AbortSignal.timeout(30_000),
            body: ["GET", "HEAD", "DELETE"].includes(method) ? undefined : body,
            headers: { ...sent, Authorization: `AWS4-HMAC-SHA256 Credential=${this.accessKey}/${time.slice(0, 8)}/${this.region}/s3/aws4_request, `
                + `SignedHeaders=${Object.keys(signed).sort().join(";")}, Signature=${proof}` } });
        const bytes = Buffer.from(await response.arrayBuffer());
        if (method === "POST" && query?.uploads === "" && response.status === 200) this.created.uploads.set(/<UploadId>([^<]+)</.exec(bytes)[1], key);
        return { status: response.status, headers: response.headers, bytes, code: /<Code>(\w+)</.exec(bytes.subarray(0, 4096))?.[1] };
    }

    // A link as Vaultwarden issues it. `at` is the time on the clock that signs it.
    presign(key, seconds, at = Date.now()) {
        const time = amzDate(at);
        const url = this.url(key, { "X-Amz-Algorithm": "AWS4-HMAC-SHA256", "X-Amz-Credential": `${this.accessKey}/${time.slice(0, 8)}/${this.region}/s3/aws4_request`,
            "X-Amz-Date": time, "X-Amz-Expires": seconds, "X-Amz-SignedHeaders": "host", ...(this.token && { "X-Amz-Security-Token": this.token }) });
        url.searchParams.set("X-Amz-Signature", this.sign("GET", url, { host: url.host }, "UNSIGNED-PAYLOAD", time));
        return url.href;
    }

    async expect(statuses, ...request) {
        const answer = await this.request(...request);
        if (!statuses.includes(answer.status)) throw new Error(`S3 ${request[0]} answered ${answer.status} ${answer.code ?? ""}`);
        return answer;
    }

    async get(key) {
        const { status, bytes } = await this.expect([200, 404], "GET", key);
        return status === 200 ? bytes : undefined;
    }

    put = (key, body) => this.expect([200], "PUT", key, { body });
    delete = (key) => this.expect([200, 204], "DELETE", key);

    // What the store lists below `prefix`, relative to the folder. One page, which is enough for a single test. A key that
    // isn't in the folder at all shows that the store ignored the prefix, so it is kept, and marked.
    async #entries(send, prefix, query, element) {
        const root = this.prefix && `${this.prefix}/`;
        const { status, bytes, code } = await send("GET", "", { query: { ...query, prefix: root + prefix } });
        if (status !== 200) throw new Error(`S3 listing answered ${status} ${code ?? ""}`);
        return Array.from(bytes.toString().matchAll(new RegExp(`<${element}>.*?</${element}>`, "gs")), ([entry]) => {
            const key = /<Key>([^<]+)</.exec(entry)[1];
            return { key: key.startsWith(root) ? key.slice(root.length) : `outside the folder: ${key}`, uploadId: /<UploadId>([^<]+)</.exec(entry)?.[1] };
        });
    }

    #sending = (...args) => this.request(...args);
    list = async (prefix, send = this.#sending) => (await this.#entries(send, prefix, { "list-type": "2" }, "Contents")).map(({ key }) => key);
    // Multipart uploads that were neither completed nor aborted
    uploads = (prefix, send = this.#sending) => this.#entries(send, prefix, { uploads: "" }, "Upload");

    // In a versioned bucket, a deletion adds a marker and keeps the bytes, so nothing here could clean up.
    async assertUnversioned() {
        const { status, code, bytes } = await this.request("GET", "", { query: { versioning: "" } });
        if (status === 501 || code === "NotImplemented") return;
        const text = bytes.toString();
        if (status !== 200 || !text.includes("<VersioningConfiguration")) {
            throw new Error(`Refused: can't tell whether the bucket ${this.bucket} is versioned, as the store answered ${status} ${code ?? ""}. This needs s3:GetBucketVersioning.`);
        }
        const state = /<Status>(\w+)</.exec(text)?.[1];
        if (state) throw new Error(`Refused: versioning of the bucket ${this.bucket} is ${state}, so deleted test objects would stay. Use a disposable bucket that never had versioning.`);
    }

    // Stops new requests, waits for those in flight, and then removes what this run created. All of it has to be below
    // `prefix`, which only this run uses. Throws if something is left there, which it names and doesn't delete.
    async cleanup(prefix) {
        this.stopped = true;
        while (this.#pending.size) await Promise.allSettled(this.#pending);
        const failures = [];
        const send = (...args) => this.#send(...args);
        const each = async (items, run) => {
            const queue = [...items];
            await Promise.all(Array.from({ length: 16 }, async () => {
                while (queue.length) {
                    const item = queue.shift();
                    await run(item).catch((error) => failures.push(`${[item].flat().at(-1)}: ${error.message}`));
                }
            }));
        };
        const remove = async (key, query) => {
            if (!key.startsWith(prefix)) throw new Error(`not below ${prefix}, so it was not deleted`);
            for (let attempt = 1; ; attempt++) {
                const answer = await send("DELETE", key, { query }).catch((error) => ({ status: error.message }));
                if ([200, 204, 404].includes(answer.status)) return;
                if (attempt === 3) throw new Error(`deletion answered ${answer.status} ${answer.code ?? ""}`);
                await new Promise((done) => setTimeout(done, attempt * 200));
            }
        };
        await each(this.created.uploads, ([uploadId, key]) => remove(key, { uploadId }));
        await each(this.created.keys, (key) => remove(key));
        await each(this.created.keys, async (key) => {
            const { status } = await send("GET", key);
            if (status !== 404) throw new Error(`GET answers ${status} after its deletion`);
        });
        for (const list of [async () => (await this.list(prefix, send)).map((key) => ({ key })), () => this.uploads(prefix, send)]) {
            try {
                for (const { key, uploadId } of await list()) {
                    if (key.startsWith(prefix)) failures.push(`${key}: still listed${uploadId ? `, as the upload ${uploadId}` : ""}`);
                }
            } catch (error) {
                failures.push(error.message);
            }
        }
        if (failures.length) throw new Error(`${failures.length} problems: ${failures.slice(0, 5).join("; ")}`);
        return `${this.created.keys.size} objects and ${this.created.uploads.size} multipart uploads removed`;
    }

    async multipart(key, parts) {
        const { bytes } = await this.expect([200], "POST", key, { query: { uploads: "" } });
        const uploadId = /<UploadId>([^<]+)</.exec(bytes)[1];
        const tags = await Promise.all(parts.map(async (body, i) =>
            (await this.expect([200], "PUT", key, { query: { partNumber: i + 1, uploadId }, body })).headers.get("etag")));
        return {
            uploadId, tags,
            complete: ({ headers, order = tags.map((_, i) => i), etags = tags } = {}) => this.request("POST", key, { query: { uploadId }, headers,
                body: `<CompleteMultipartUpload>${order.map((i) => `<Part><PartNumber>${i + 1}</PartNumber><ETag>${etags[i]}</ETag></Part>`).join("")}</CompleteMultipartUpload>` }),
            abort: () => this.request("DELETE", key, { query: { uploadId } }),
        };
    }
}
