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

    async request(method, key, { query, headers = {}, body = "", secret } = {}) {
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

    // What is stored below `prefix`, relative to the folder. One page, which is enough for a single test.
    async #entries(prefix, query, element) {
        const root = this.prefix && `${this.prefix}/`;
        const { bytes } = await this.expect([200], "GET", "", { query: { ...query, prefix: root + prefix } });
        return Array.from(bytes.toString().matchAll(new RegExp(`<${element}>.*?</${element}>`, "gs")), ([entry]) => ({
            key: /<Key>([^<]+)</.exec(entry)[1].slice(root.length), uploadId: /<UploadId>([^<]+)</.exec(entry)?.[1],
        }));
    }

    list = async (prefix) => (await this.#entries(prefix, { "list-type": "2" }, "Contents")).map(({ key }) => key);
    // Multipart uploads that were neither completed nor aborted
    uploads = (prefix) => this.#entries(prefix, { uploads: "" }, "Upload");

    async clear(prefix) {
        await Promise.all([...(await this.list(prefix)).map((key) => this.delete(key)), ...(await this.uploads(prefix)).map(({ key, uploadId }) =>
            this.expect([200, 204, 404], "DELETE", key, { query: { uploadId } }))]);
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
