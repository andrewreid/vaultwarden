import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, writeFile, rm, realpath } from "node:fs/promises";
import { request } from "node:http";
import { createServer } from "node:https";
import { createServer as tcpServer } from "node:net";
import { createRequire } from "node:module";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { promisify } from "node:util";
import { Lab } from "./lab.mjs";
import { Recorder, signUp } from "../standalone-baseline/lib.mjs";
import { createOrganization, join as joinOrganization } from "../standalone-baseline/through-proxy.mjs";

const assets = process.env.VW_IAM06_ASSETS;
assert.ok(assets && process.env.VW_IAM06_CHROME, "Use tools/fault-environment/run.sh iam06");
const require = createRequire(join(assets, "playwright/package.json"));
const { chromium, expect } = require("@playwright/test");
const exec = promisify(execFile);
const bwPath = join(assets, "bw");
const certPath = join(assets, "iam06.crt");
const sandboxPath = join(assets, "lab-only.sb");
const password = "Fixture-only Strong Vault Passphrase 31!";
const oldName = "IAM06 revision one";
const newName = "IAM06 revision two";
const syncPath = "/api/sync";
const revisionPath = "/api/accounts/revision-date";
const tokenPath = "/identity/connect/token";
const claims = (jwt) => JSON.parse(Buffer.from(jwt.split(".")[1], "base64url"));
const isSync = (path) => path === syncPath || path === revisionPath;
const isPrelogin = (path) => /\/prelogin(?:\/|$)/.test(path);
const isLogin = (path) => isPrelogin(path) || path === tokenPath;
const pathOf = (url) => new URL(url, "http://127.0.0.1").pathname;

let lab;
let browser;
let ingress;
let closePromise;
let fixtureNumber = 0;

// One origin with exactly one upstream at a time. Dropping the listener produces real TCP refusal.
// The lab deliberately does not forward websockets: recovery here is driven by the UI or bw sync.
class Ingress {
    rows = [];
    replica = "A";
    inject;
    port;
    constructor(tls) {
        this.server = createServer(tls, (incoming, reply) => this.forward(incoming, reply));
    }

    forward(incoming, reply) {
        const { replica } = this;
        const path = pathOf(incoming.url);
        const row = { replica, path };
        reply.on("finish", () => {
            if (isSync(path) || path === tokenPath || isPrelogin(path) ||
                (incoming.method === "PUT" && /^\/api\/ciphers\/[^/]+$/.test(path))) {
                this.rows.push({
                    ...row, status: reply.statusCode,
                });
            }
        });
        const fault = this.inject?.(path);
        if (fault) {
            row.retryAfter = fault.headers["retry-after"];
            reply.writeHead(fault.status, fault.headers).end(fault.body);
            return;
        }
        const upstream = request(lab.server(replica).url + incoming.url, {
            method: incoming.method, headers: { ...incoming.headers, "x-forwarded-proto": "https" }, agent: false,
        }, (response) => {
            row.retryAfter = response.headers["retry-after"];
            reply.writeHead(response.statusCode, response.headers);
            response.pipe(reply);
            response.on("error", () => reply.destroy());
        });
        upstream.on("error", () => reply.destroy());
        reply.on("close", () => upstream.destroy());
        incoming.pipe(upstream);
    }

    get origin() { return `https://127.0.0.1:${this.port}`; }

    async open() {
        const ready = once(this.server, "listening");
        this.server.listen(this.port ?? 0, "127.0.0.1");
        await ready;
        this.port = this.server.address().port;
    }

    async close() {
        if (!this.server.listening) return;
        const closed = once(this.server, "close");
        this.server.close();
        this.server.closeAllConnections();
        await closed;
    }

    // Positive status assertions only consume results from the specified phase and route.
    seen(start, replica, path, status) {
        return this.rows.slice(start).find((row) => row.replica === replica && row.path === path && row.status === status);
    }
}

function close() {
    return closePromise ??= (async () => {
        const results = await Promise.allSettled([browser?.close(), ingress?.close(), lab?.close()]);
        if (lab && !lab.keepEvidence) await rm(lab.evidence, { recursive: true, force: true });
        const errors = results.filter(({ status }) => status === "rejected").map(({ reason }) => reason);
        if (errors.length) throw new AggregateError(errors, "IAM-06 cleanup failed");
    })();
}

for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143]]) {
    process.on(signal, () => close().finally(() => process.exit(code)));
}

before(async () => {
    const keyPath = join(assets, "iam06.key");
    await exec("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        "-keyout", keyPath, "-out", certPath], { timeout: 10_000 });
    ingress = new Ingress({ key: await readFile(keyPath), cert: await readFile(certPath) });
    await ingress.open();
    await isolateClients();
    lab = new Lab({
        DOMAIN: ingress.origin, WEB_VAULT_ENABLED: "true", WEB_VAULT_FOLDER: join(assets, "web-vault"),
        PUSH_ENABLED: "false", _ENABLE_SMTP: "false", CLIENT_SUPPRESS_ONBOARDING: "true",
    });
    await lab.start();
    const probe = new Cli(join(assets, "bw-version"));
    await probe.configure();
    const { stdout: version } = await probe.run(["--version"]);
    assert.equal(version, "2026.11.0");
    const home = join(assets, "chrome-home");
    await mkdir(home);
    const launcher = join(assets, "chromium-in-sandbox");
    await writeFile(launcher, '#!/bin/sh\nexec /usr/bin/sandbox-exec -f "$IAM06_SANDBOX" "$IAM06_CHROMIUM" "$@"\n', { mode: 0o700 });
    browser = await chromium.launch({
        executablePath: launcher,
        env: { PATH: process.env.PATH, HOME: home, TMPDIR: home,
            IAM06_SANDBOX: sandboxPath, IAM06_CHROMIUM: process.env.VW_IAM06_CHROME },
    });
    assert.equal(browser.version(), "159.0.8154.6");
    lab.event("iam06-clients", { bw: version.trim(), web: "2026.11.5", chromium: browser.version(),
        platform: process.platform, architecture: process.arch });
});
after(close);

async function isolateClients() {
    assert.equal(process.platform, "darwin", "No supported client sandbox on this host");
    await writeFile(sandboxPath, `(version 1)
(allow default)
(deny network-outbound)
(deny mach-lookup (global-name "com.apple.mDNSResponder"))
(allow network-outbound (remote ip "localhost:${ingress.port}"))
`, { mode: 0o600 });

    // A listening second loopback port distinguishes sandbox denial from a server being down.
    const decoy = tcpServer((socket) => socket.end());
    try {
        const ready = once(decoy, "listening");
        decoy.listen(0, "127.0.0.1");
        await ready;
        const nc = (port) => ["-nvz", "-w", "2", "127.0.0.1", String(port)];
        await exec("/usr/bin/nc", nc(decoy.address().port), { timeout: 3_000 });
        await exec("/usr/bin/sandbox-exec", ["-f", sandboxPath, "/usr/bin/nc", ...nc(ingress.port)], { timeout: 3_000 });
        await assert.rejects(
            exec("/usr/bin/sandbox-exec", ["-f", sandboxPath, "/usr/bin/nc", ...nc(decoy.address().port)], { timeout: 3_000 }),
            { code: 1, stderr: /operation not permitted|permission denied/i },
        );
    } finally {
        await new Promise((resolve) => decoy.close(resolve));
    }
}

async function webPage(t) {
    const context = await browser.newContext({
        baseURL: ingress.origin, ignoreHTTPSErrors: true, serviceWorkers: "block",
    });
    t.after(() => context.close());
    await context.route((url) => url.origin !== ingress.origin, (route) => route.abort());
    const page = await context.newPage();
    page.setDefaultTimeout(9_000);
    return page;
}

const accountMenu = (page) => page.getByRole("button", { name: "IAM06 fixture", exact: true });
const unlockPrompt = (page) => page.getByRole("heading", { name: "Your vault is locked" });
const loginPrompt = (page) => page.getByRole("heading", { name: "Log in", exact: true });
const item = (page, name) => page.getByRole("button", { name, exact: true });
const passwordField = (page) => page.getByRole("textbox", { name: "Master password * (required)", exact: true });

async function register(page, email) {
    await page.goto("/");
    await page.getByRole("link", { name: "Create account" }).click();
    await page.getByLabel(/Email address/).fill(email);
    await page.getByLabel("Name", { exact: true }).fill("IAM06 fixture");
    await page.getByRole("button", { name: "Continue" }).click();
    await passwordField(page).fill(password);
    await page.getByRole("textbox", { name: "Confirm master password * (" }).fill(password);
    await page.getByRole("checkbox", { name: "Check known data breaches for this password" }).uncheck();
    const loggedIn = page.waitForResponse((r) => pathOf(r.url()) === tokenPath && r.ok());
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page).toHaveTitle("Vaults | Vaultwarden Web");
    await page.getByRole("button", { name: "Add item", exact: true }).click();
    await page.getByRole("textbox", { name: "Item name * (required)" }).fill(oldName);
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await page.getByRole("dialog", { name: "View login" }).getByRole("button", { name: "Close" }).click();
    await expect(item(page, oldName)).toBeVisible();
    const login = await loggedIn;
    return {
        access: (await login.json()).access_token,
        hash: new URLSearchParams(login.request().postData()).get("password"),
    };
}

async function prepareLogin(page, email) {
    await page.goto("/");
    await page.getByLabel(/Email address/).fill(email);
    await page.getByRole("button", { name: "Continue" }).click();
    await passwordField(page).fill(password);
}

async function lockWeb(page) {
    await accountMenu(page).click();
    await page.getByRole("menuitem", { name: "Lock now" }).click();
    await expect(unlockPrompt(page)).toBeVisible();
}

async function unlockWeb(page) {
    await page.getByTestId("lock-master-password-input").fill(password);
    await page.getByTestId("lock-master-password-unlock-button").click();
}

async function webSync(page) {
    // Route away from the vault and enter it again without reloading the tab.
    await page.evaluate(() => { location.hash = "#/settings/account"; });
    await expect(page.getByRole("heading", { name: "My account", exact: true })).toBeVisible();
    await page.evaluate(() => { location.hash = "#/vault"; });
}

async function webHasNew(page) {
    await expect(item(page, newName), "web retains the newer revision").toBeVisible({ timeout: 4_000 });
    await expect(item(page, oldName)).toHaveCount(0);
    await expect(loginPrompt(page)).toHaveCount(0);
}

class Cli {
    session;
    #configured = false;

    constructor(dir) {
        this.dir = dir;
    }

    async run(args, { allowFailure = false, session = this.session } = {}) {
        const home = join(this.dir, "home");
        const data = join(this.dir, "data");
        const env = {
            PATH: process.env.PATH, LANG: "en_US.UTF-8", HOME: home, TMPDIR: home,
            BITWARDENCLI_APPDATA_DIR: data, BW_FIXTURE_PASSWORD: password,
            NODE_EXTRA_CA_CERTS: certPath,
            ...(session && { BW_SESSION: session }),
        };
        const scratch = `${await realpath(assets)}/`;
        assert.ok((await realpath(env.HOME)).startsWith(scratch) &&
            (await realpath(env.BITWARDENCLI_APPDATA_DIR)).startsWith(scratch), "bw requires its scratch profile and home");
        if (!this.#configured) assert.deepEqual(args, ["config", "server", ingress.origin], "configure bw before other commands");
        try {
            const { stdout } = await exec("/usr/bin/sandbox-exec", ["-f", sandboxPath, bwPath, ...args],
                { env, timeout: 25_000, maxBuffer: 4 * 1024 * 1024 });
            return { stdout: stdout.trim(), ok: true };
        } catch (error) {
            assert.ok(Number.isInteger(error.code), `bw ${args[0]} did not finish normally`);
            assert.ok(allowFailure, `bw ${args[0]} failed (exit ${error.code})`);
            return { error: error.stderr.trim(), ok: false };
        }
    }

    async configure() {
        await mkdir(this.dir);
        await mkdir(join(this.dir, "home"));
        await mkdir(join(this.dir, "data"));
        await this.run(["config", "server", ingress.origin]);
        this.#configured = true;
    }

    async accessToken(expireLocally = false) {
        const file = join(this.dir, "data", "data.json");
        const data = JSON.parse(await readFile(file, "utf8"));
        const key = `user_${data.global_account_activeAccountId}_token_accessToken`;
        const token = data[key];
        assert.equal(typeof token, "string");
        if (expireLocally) {
            // Exercise the expiry branch without waiting two hours. This only changes the
            // disposable local copy. The original server-issued refresh token is untouched.
            const [header, , signature] = token.split(".");
            const payload = { ...claims(token), exp: Math.floor(Date.now() / 1000) - 60 };
            data[key] = [header, Buffer.from(JSON.stringify(payload)).toString("base64url"), signature].join(".");
            await writeFile(file, JSON.stringify(data), { mode: 0o600 });
        }
        return token;
    }

    async login(email, allowFailure = false) {
        const result = await this.run(["login", email, "--passwordenv", "BW_FIXTURE_PASSWORD", "--raw"], { allowFailure });
        if (result.ok) {
            assert.ok(result.stdout.length > 0, "login returned an unlock session");
            this.session = result.stdout;
        }
        return result;
    }

    async unlock() {
        this.session = (await this.run(["unlock", "--passwordenv", "BW_FIXTURE_PASSWORD", "--raw"])).stdout;
        assert.ok(this.session.length > 0);
    }

    async status(status) {
        const { stdout } = await this.run(["status"]);
        assert.equal(JSON.parse(stdout).status, status);
    }

    async read(id) {
        return JSON.parse((await this.run(["get", "item", id])).stdout);
    }

    async hasNew(id) {
        assert.equal((await this.read(id)).name, newName, "CLI retains the newer revision");
        await this.status("unlocked");
    }

    async sync({ ok = true, force = true } = {}) {
        const result = await this.run(force ? ["sync", "--force"] : ["sync"], { allowFailure: !ok });
        assert.equal(result.ok, ok, "bw sync exit status");
        return result;
    }

    async edit(id, name, allowFailure = false) {
        const edited = { ...await this.read(id), name };
        return this.run(["edit", "item", id, Buffer.from(JSON.stringify(edited)).toString("base64")], { allowFailure });
    }
}

async function seed(t, from, beforeEdit) {
    ingress.replica = from;
    const number = ++fixtureNumber;
    const email = `iam06-${number}@example.com`;
    const page = await webPage(t);
    const auth = await register(page, email);
    const cli = new Cli(join(assets, `bw-${number}`));
    await cli.configure();
    await cli.login(email);
    await cli.sync();
    const { id } = await cli.read(oldName);
    await page.reload();
    await expect(unlockPrompt(page)).toBeVisible();
    await unlockWeb(page);
    await expect(item(page, oldName)).toBeVisible();
    await beforeEdit?.();
    await cli.edit(id, newName);
    await cli.sync();
    await cli.hasNew(id);
    await page.reload();
    await expect(unlockPrompt(page)).toBeVisible();
    await unlockWeb(page);
    await webHasNew(page);
    return { cli, page, id, email, auth };
}

const phase = (name, details) => lab.event(`iam06-${name}`, details);

for (const [from, to] of [["A", "B"], ["B", "A"]]) {
    test(`handoff ${from} to ${to}: authority outage and recovery preserve the newer view`, { timeout: 110_000 }, async (t) => {
        const { cli, page, id } = await seed(t, from);
        await lab.db.stop();
        ingress.replica = to;
        try {
            const mark = ingress.rows.length;
            await cli.sync({ ok: false });
            const refresh = ingress.seen(mark, to, tokenPath, 503);
            assert.equal(refresh?.retryAfter, "5", JSON.stringify(ingress.rows.slice(mark)));
            await cli.hasNew(id);

            const [, revision] = await Promise.all([
                webSync(page),
                page.waitForResponse((r) => pathOf(r.url()) === revisionPath && r.status() === 503),
            ]);
            assert.equal(revision.headers()["retry-after"], "5");
            assert.deepEqual(await revision.json(), { error: "temporarily_unavailable" });
            await webHasNew(page);
            phase("authority-outage", { from, to, cliRefresh: 503, webRevision: 503, retryAfter: 5, retainedNewer: true });
        } finally {
            await lab.db.restart();
        }
        const recovery = ingress.rows.length;
        await cli.sync();
        await cli.hasNew(id);
        assert.ok(ingress.seen(recovery, to, syncPath, 200), "CLI sync reached the destination replica");
        await lockWeb(page);
        const browserRecovery = ingress.rows.length;
        await Promise.all([unlockWeb(page), page.waitForResponse((r) => pathOf(r.url()) === syncPath && r.ok())]);
        await webHasNew(page);
        assert.ok(ingress.seen(browserRecovery, to, syncPath, 200), "web sync reached the destination replica");
        phase("recovery", { from, to, sync: 200, retainedNewer: true });
    });
}

const jsonFault = (status, value) => ({
    status, headers: { "content-type": "application/json", "cache-control": "no-store" }, body: JSON.stringify(value),
});
const unavailable = {
    ...jsonFault(503, { error: "temporarily_unavailable" }),
    headers: { ...jsonFault(503, {}).headers, "retry-after": "5" },
};
const futureRevision = () => jsonFault(200, Date.now() + 24 * 60 * 60 * 1000);

test("an older PostgreSQL copy rolls back forced sync and ordinary sync can stay stale on return",
    { timeout: 100_000 }, async (t) => {
        const snapshot = "iam06_older";
        const { cli, page, id } = await seed(t, "A", async () => {
            await Promise.all(["A", "B"].map((replica) => lab.replicaFault(replica, "stop")));
            await lab.db.cloneDatabase(snapshot);
            await lab.replicaFault("A", "restart");
            await lab.replicaFault("B", "restart", { DATABASE_URL: lab.db.url("B", snapshot) });
        });

        const ordinary = async (replica, name) => {
            const mark = ingress.rows.length;
            await cli.sync({ force: false });
            assert.equal((await cli.read(id)).name, name);
            await Promise.all([webSync(page),
                page.waitForResponse((r) => pathOf(r.url()) === revisionPath && r.ok())]);
            await expect(item(page, name)).toBeVisible();
            assert.ok(ingress.seen(mark, replica, revisionPath, 200));
            assert.equal(ingress.seen(mark, replica, syncPath, 200), undefined, "only revision checks should run");
        };
        const force = async (replica, name) => {
            const mark = ingress.rows.length;
            await cli.sync();
            assert.equal((await cli.read(id)).name, name);
            assert.ok(ingress.seen(mark, replica, syncPath, 200));
            await lockWeb(page);
            const browserMark = ingress.rows.length;
            await Promise.all([unlockWeb(page),
                page.waitForResponse((r) => pathOf(r.url()) === syncPath && r.ok())]);
            await expect(item(page, name)).toBeVisible();
            assert.ok(ingress.seen(browserMark, replica, syncPath, 200));
        };

        try {
            ingress.replica = "B";
            await ordinary("B", newName);
            await force("B", oldName);
            await assert.rejects(() => cli.hasNew(id), { message: /CLI retains the newer revision/ });
            await assert.rejects(() => webHasNew(page), { message: /web retains the newer revision/ });
            ingress.replica = "A";
            await ordinary("A", oldName);

            const mark = ingress.rows.length;
            const rejected = await cli.edit(id, "IAM06 stale edit", true);
            assert.equal(rejected.ok, false);
            assert.match(rejected.error, /out of date/i);
            assert.ok(ingress.seen(mark, "A", `/api/ciphers/${id}`, 400), "authority rejected the stale edit");

            await force("A", newName);
            phase("older-database", { ordinaryOnB: "newer", forcedOnB: "older",
                ordinaryBackOnA: "older", forcedBackOnA: "newer", staleWriteOnA: 400 });
        } finally {
            ingress.replica = "A";
            await lab.replicaFault("B", "restart");
        }
    });

test("negative control: false full-sync 401 logs out both clients", { timeout: 90_000 }, async (t) => {
    const { cli, page, id } = await seed(t, "A");
    ingress.replica = "B";

    try {
        ingress.inject = (path) => path === syncPath ? unavailable : path === revisionPath ? futureRevision() : undefined;
        await cli.sync({ ok: false });
        await cli.hasNew(id);
        await Promise.all([webSync(page), page.waitForResponse((r) => pathOf(r.url()) === syncPath && r.status() === 503)]);
        await webHasNew(page);
        phase("sync-fault", { clients: ["bw", "web"], to: "B", sync: 503, retainedNewer: true });

        const mark = ingress.rows.length;
        ingress.inject = (path) => path === syncPath ? jsonFault(401, { error: "Unauthorized" })
            : path === revisionPath ? futureRevision() : undefined;
        // Both real clients process the stub fault through the same calls used by the retention assertions.
        await cli.sync({ ok: false });
        await cli.status("unauthenticated");
        assert.equal((await cli.run(["get", "item", id], { allowFailure: true })).ok, false);
        await webSync(page);
        await expect(loginPrompt(page)).toBeVisible();
        await expect(item(page, newName)).toHaveCount(0);
        assert.ok(ingress.rows.slice(mark).filter(({ path, status }) => path === syncPath && status === 401).length >= 4,
            "both clients retried sync and received a second 401");
        phase("negative-control", { substitution: "sync 401", detectedBy: ["bw signed out", "web login prompt"] });
    } finally {
        ingress.inject = undefined;
    }
});

test("unreachable origin: CLI restart and web in-memory unlock versus reload", { timeout: 85_000 }, async (t) => {
    const { cli, page, id } = await seed(t, "B");
    ingress.replica = "A";
    await ingress.close();
    try {
        assert.match((await cli.sync({ ok: false })).error, /ECONNREFUSED/i);
        await cli.run(["lock"]);
        cli.session = undefined;
        await cli.status("locked");
        await cli.unlock();
        await cli.hasNew(id);

        const failed = page.waitForEvent("requestfailed", (r) => pathOf(r.url()) === revisionPath);
        await webSync(page);
        assert.match((await failed).failure().errorText, /ERR_CONNECTION_REFUSED/);
        await webHasNew(page);
        await assert.rejects(() => page.reload(), { message: /ERR_CONNECTION_REFUSED/ });
        await expect(item(page, newName)).toHaveCount(0);
        phase("connection-refused", { to: "A", cli: "separate processes unlock and read", web: "in-memory until reload" });
    } finally {
        await ingress.open();
    }
    await cli.sync();
    await cli.hasNew(id);
    await page.goto("/");
    await expect(unlockPrompt(page)).toBeVisible();
    await unlockWeb(page);
    await webHasNew(page);

    await lockWeb(page);
    await ingress.close();
    try {
        const failed = page.waitForEvent("requestfailed", (r) => pathOf(r.url()) === tokenPath);
        await unlockWeb(page);
        assert.match((await failed).failure().errorText, /ERR_CONNECTION_REFUSED/);
        await expect(page.getByRole("heading", { name: "All vaults" })).toBeVisible();
        await expect(item(page, newName)).toHaveCount(0);
        await expect(loginPrompt(page)).toHaveCount(0);
        phase("offline-web-unlock", { sessionKept: true, preloadedItems: false });
    } finally {
        await ingress.open();
    }
});

test("login failures leave signed-out clients without a cache", { timeout: 85_000 }, async (t) => {
    const { email, id } = await seed(t, "A");
    const page = await webPage(t);
    const cli = new Cli(join(assets, `bw-login-${fixtureNumber}`));
    await cli.configure();
    await prepareLogin(page, email);

    const webFailures = {};
    const attempt = async () => {
        await page.getByRole("button", { name: "Log in", exact: true }).click();
        await expect(passwordField(page)).toBeVisible();
        await expect(item(page, newName)).toHaveCount(0);
        await expect(page.getByRole("button", { name: "Log in", exact: true })).toBeEnabled();
    };
    ingress.replica = "B";
    await lab.db.stop();
    try {
        const [failed] = await Promise.all([
            page.waitForResponse((r) => isLogin(pathOf(r.url())) && r.status() === 503), attempt(),
        ]);
        assert.equal(failed.headers()["retry-after"], "5");
        webFailures.unavailable = pathOf(failed.url());
        const mark = ingress.rows.length;
        assert.equal((await cli.login(email, true)).ok, false);
        assert.ok(ingress.rows.slice(mark).some(({ path, replica, status, retryAfter }) =>
            isPrelogin(path) && replica === "B" && status === 503 && retryAfter === "5"));
        await cli.status("unauthenticated");
    } finally {
        await lab.db.restart();
    }
    await ingress.close();
    try {
        const [refused] = await Promise.all([
            page.waitForEvent("requestfailed", (r) => isLogin(pathOf(r.url()))), attempt(),
        ]);
        assert.match(refused.failure().errorText, /ERR_CONNECTION_REFUSED/);
        webFailures.refused = pathOf(refused.url());
        assert.equal((await cli.login(email, true)).ok, false);
        await cli.status("unauthenticated");
    } finally {
        await ingress.open();
    }
    const loginRoute = (url) => isLogin(url.pathname);
    await page.route(loginRoute, (route) => route.abort("timedout"));
    const [timeout] = await Promise.all([
        page.waitForEvent("requestfailed", (r) => isLogin(pathOf(r.url()))), attempt(),
    ]);
    assert.match(timeout.failure().errorText, /ERR_TIMED_OUT/);
    webFailures.simulatedTimeout = pathOf(timeout.url());
    await page.unroute(loginRoute);
    await page.getByRole("button", { name: "Log in", exact: true }).click();
    await webHasNew(page);
    await cli.login(email);
    await cli.sync();
    await cli.hasNew(id);
    phase("signed-out-login", { to: "B", bw: ["503", "refused"], web: webFailures, recovery: true });
});

test("access expiry, failed refresh and timeout preserve existing sessions", { timeout: 100_000 }, async (t) => {
    const { cli, page, id, auth } = await seed(t, "A");
    const expiredTime = (claims(auth.access).exp + 180) * 1000;
    await page.clock.setSystemTime(expiredTime);
    assert.ok(await page.evaluate(() => Date.now()) >= expiredTime);
    await cli.accessToken(true);
    ingress.replica = "B";

    const mark = ingress.rows.length;
    await lab.db.stop();
    try {
        await cli.sync({ ok: false });
        const response = ingress.seen(mark, "B", tokenPath, 503);
        assert.equal(response?.retryAfter, "5");
        assert.ok(!ingress.rows.slice(mark).some(({ path }) => isSync(path)), "CLI refresh precedes sync after expiry");
        await cli.hasNew(id);
        const refresh = page.waitForResponse((r) => pathOf(r.url()) === tokenPath && r.status() === 503);
        await webSync(page);
        await refresh;
        await webHasNew(page);
    } finally {
        await lab.db.restart();
        await page.clock.setSystemTime(Date.now());
    }

    // Simulate Chromium reporting a timeout when an otherwise unchanged request ends.
    ingress.inject = (path) => path === revisionPath ? futureRevision() : undefined;
    try {
        for (const [path, glob] of [[tokenPath, "**/identity/connect/token"], [syncPath, "**/api/sync?*"]]) {
            const timedOut = page.waitForEvent("requestfailed", (r) => pathOf(r.url()) === path);
            await page.route(glob, (route) => route.abort("timedout"));
            await webSync(page);
            assert.match((await timedOut).failure().errorText, /ERR_TIMED_OUT/);
            await webHasNew(page);
            await page.unroute(glob);
        }
    } finally {
        ingress.inject = undefined;
    }
    await cli.sync();
    await cli.hasNew(id);
    await lockWeb(page);
    await unlockWeb(page);
    await webHasNew(page);
    phase("expiry-and-timeout", { to: "B", expiry: "client-side only", refresh: 503, chromiumTimeouts: ["refresh", "sync"] });
});

for (const action of ["security stamp", "admin deauthorize", "device removal"]) {
    test(`offline revocation: ${action} then authoritative reconnect`, { timeout: 85_000 }, async (t) => {
        const { cli, page, id, auth } = await seed(t, "A");
        const { sub: user, device: webDevice } = claims(auth.access);
        const { device: cliDevice } = claims(await cli.accessToken());
        for (const value of [user, webDevice, cliDevice]) assert.match(value, /^[a-f0-9-]{36}$/);
        assert.notEqual(webDevice, cliDevice);
        await ingress.close();

        const writer = new Recorder(lab.server("B"));
        try {
            if (action === "security stamp") {
                assert.ok(auth.hash, "browser password grant supplied a master password hash");
                const { status } = await writer.call(action, "POST", "/api/accounts/security-stamp", {
                    token: auth.access, json: { masterPasswordHash: auth.hash },
                });
                assert.equal(status, 200);
            } else if (action === "admin deauthorize") {
                const { status } = await writer.call(action, "POST", `/admin/users/${user}/deauth`, { json: {} });
                assert.equal(status, 200);
            } else {
                assert.equal((await writer.call(action, "DELETE", `/api/devices/${webDevice}`, { token: auth.access })).status, 404);
                assert.equal((await writer.call(action, "POST", `/api/devices/${webDevice}/deactivate`, { token: auth.access })).status, 404);
                // Simulate complete removal of these device rows. Vaultwarden has no public single-device revocation route.
                const removed = await lab.db.sql(`DELETE FROM devices WHERE user_uuid = '${user}' AND uuid IN ('${webDevice}', '${cliDevice}') RETURNING uuid`);
                assert.equal(removed.split("\n").length, 2);
            }
            await cli.hasNew(id);
            const refused = page.waitForEvent("requestfailed", (r) => pathOf(r.url()) === revisionPath);
            await webSync(page);
            assert.match((await refused).failure().errorText, /ERR_CONNECTION_REFUSED/);
            await webHasNew(page);
        } finally {
            ingress.replica = "B";
            await ingress.open();
        }
        const mark = ingress.rows.length;
        await cli.sync({ ok: false });
        await cli.status("unauthenticated");
        assert.equal((await cli.run(["get", "item", id], { allowFailure: true })).ok, false);
        assert.ok(ingress.seen(mark, "B", tokenPath, 400));

        await page.clock.setSystemTime((claims(auth.access).exp + 180) * 1000);
        const rejected = page.waitForResponse((r) => pathOf(r.url()) === tokenPath && r.status() === 400);
        await webSync(page);
        assert.deepEqual(await (await rejected).json(), { error: "invalid_grant" });
        await expect(loginPrompt(page)).toBeVisible();
        await expect(item(page, newName)).toHaveCount(0);
        phase("revocation", { action, target: "B", readableWhileOffline: true, cliRefresh: 400, webRefresh: "invalid_grant" });
    });
}

test("organization policy publication: no maximum timeout or require SSO; PIN removal is delivered", async () => {
    const recorder = new Recorder(lab.server("A"));
    const owner = await signUp(recorder, "policy-owner");
    const member = await signUp(recorder, "policy-member");
    const { id } = await createOrganization(owner);
    await joinOrganization(owner, id, [], [member]);

    for (const type of [4, 9]) {
        const result = await owner.call("PUT", `/api/organizations/${id}/policies/${type}`, {
            policy: { enabled: true, data: {} },
        });
        assert.equal(result.status, 400);
        assert.match(result.body.message, /unsupported policy/i);
    }
    await owner.ok("PUT", `/api/organizations/${id}/policies/14`, { policy: { enabled: true, data: null } });
    const observed = await new Recorder(lab.server("B")).call("policy", "GET", syncPath, { token: member.token });
    assert.equal(observed.status, 200);
    assert.ok(observed.body.policies.some((p) => p.organizationId === id && p.type === 14 && p.enabled));
    assert.ok(!observed.body.policies.some((p) => p.organizationId === id && [4, 9].includes(p.type)));
    phase("organization-policy", { from: "A", to: "B", pinRemovalDelivered: true, unsupportedTypes: [4, 9] });
});

test("local logout discards access even before the network returns", { timeout: 80_000 }, async (t) => {
    const { cli, page, id } = await seed(t, "A");
    await cli.run(["logout"]);
    cli.session = undefined;
    await cli.status("unauthenticated");
    await accountMenu(page).click();
    await page.getByRole("menuitem", { name: "Log out" }).click();
    const confirmation = page.getByRole("dialog").getByRole("button", { name: "Log out", exact: true });
    if (await confirmation.isVisible()) await confirmation.click();
    await expect(loginPrompt(page)).toBeVisible();

    await ingress.close();
    try {
        assert.equal((await cli.run(["unlock", "--passwordenv", "BW_FIXTURE_PASSWORD", "--raw"], { allowFailure: true })).ok, false);
        assert.equal((await cli.run(["get", "item", id], { allowFailure: true })).ok, false);
        await expect(item(page, newName)).toHaveCount(0);
        const reopened = await webPage(t);
        await assert.rejects(() => reopened.goto("/"), { message: /ERR_CONNECTION_REFUSED/ });
        phase("local-logout", { offlineCache: false, webReopen: "refused" });
    } finally {
        await ingress.open();
    }
});

test("server SSO-only cutover: cached native session survives offline, then refresh demands login", { timeout: 100_000 }, async (t) => {
    const { cli, page, id } = await seed(t, "B");
    await ingress.close();
    const sso = {
        SSO_ENABLED: "true", SSO_ONLY: "true", SSO_AUTHORITY: "http://127.0.0.1:9",
        SSO_CLIENT_ID: "fixture", SSO_CLIENT_SECRET: "fixture",
    };
    try {
        await lab.replicaFault("A", "restart", sso);
        await lab.replicaFault("B", "restart", sso);
        await cli.hasNew(id);
        const refused = page.waitForEvent("requestfailed", (r) => pathOf(r.url()) === revisionPath);
        await webSync(page);
        assert.match((await refused).failure().errorText, /ERR_CONNECTION_REFUSED/);
        await webHasNew(page);
    } finally {
        ingress.replica = "A";
        await ingress.open();
    }

    // SSO_ONLY gates new native grants and native refresh. An earlier access token
    // can still be presented until the client needs to refresh it.
    const access = await cli.accessToken();
    const destination = new Recorder(lab.server("A"));
    assert.equal((await destination.call("SSO-only", "GET", syncPath, { token: access })).status, 200);
    await cli.accessToken(true);
    const mark = ingress.rows.length;
    await cli.sync({ ok: false });
    await cli.status("unauthenticated");
    assert.ok(ingress.seen(mark, "A", tokenPath, 400));

    const denied = page.waitForResponse((r) => pathOf(r.url()) === tokenPath && r.status() === 400);
    await lockWeb(page);
    await unlockWeb(page);
    assert.deepEqual(await (await denied).json(), { error: "invalid_grant" });
    await expect(loginPrompt(page)).toBeVisible();
    await expect(item(page, newName)).toHaveCount(0);
    phase("sso-only", { target: "A", retainedOffline: true, liveAccessBeforeRefresh: true, refresh: "invalid_grant" });
});
