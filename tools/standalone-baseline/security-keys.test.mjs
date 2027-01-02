// Requests that change the security keys of one account at the same time, on one server and on two. Each key counts its
// signatures, and the count that the server keeps may never fall behind a login that it accepted.
// See docs/ha/DB-03-serialized-migrations.md.

import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { Authenticator } from "./authenticators.mjs";
import { PASSWORD_HASH, signUp } from "./lib.mjs";
import { migrate, needsPostgres, startThroughProxy } from "./through-proxy.mjs";

const ENV = { DOMAIN: "http://localhost" }; // WebAuthn needs a host name
const WEBAUTHN = 7;
const MAX_TRIES = 20; // As in src/db/models/two_factor.rs
const secret = { masterPasswordHash: PASSWORD_HASH };

const STORES_KEYS = /^UPDATE "twofactor"/;
// A removal is a transaction, which first locks the account, then the keys. Before it changes those, it forgets the
// devices that the account trusts.
const LOCKS_ACCOUNT = /^SELECT "users"\."uuid" FROM "users" .*FOR NO KEY UPDATE/;
const FORGETS_DEVICES = /^UPDATE "devices"/;
const TAKES_CHALLENGE = /^DELETE FROM "twofactor" WHERE .*"uuid" = \$1.*"data" = \$2/;

// Sends a request and waits until it is about to run a statement that matches `pattern`. Others can then be held as well.
async function hold({ proxy }, pattern, send) {
    const fault = proxy.interrupt("hold", pattern);
    const answer = send();
    await Promise.race([fault.held, answer.then((value) => assert.fail(`It wasn't held: ${JSON.stringify(value)}`))]);
    return () => {
        fault.release();
        return answer;
    };
}

class Account {
    keys = {};

    static async create({ recorder, proxy }, ...names) {
        const account = new Account();
        account.proxy = proxy;
        account.device = await signUp(recorder, "alice");
        for (const name of names) await (await account.registration(name))();
        return account;
    }

    // What `registration` and `removal` return sends the last request, that stores the keys
    async registration(name) {
        const id = name.charCodeAt(0);
        const key = new Authenticator(ENV.DOMAIN);
        const { userVerificationToken } = await this.device.ok("POST", "/api/two-factor/get-webauthn", secret);
        const { options } = await this.device.ok("POST", "/api/two-factor/get-webauthn-challenge", { userVerificationToken });
        const deviceResponse = key.register(options);
        this.keys[name] = key;
        return () => this.device.call("PUT", "/api/two-factor/webauthn", { id, name, deviceResponse, userVerificationToken });
    }

    async removal(name) {
        const { userVerificationToken } = await this.device.ok("POST", "/api/two-factor/get-webauthn", secret);
        return () => this.device.call("DELETE", "/api/two-factor/webauthn", { id: name.charCodeAt(0), userVerificationToken });
    }

    // Returns what sends the signature, to the same server if not told otherwise
    async login(server, name) {
        const { id } = server.recorder.device(this.device.account, `with ${name}`);
        const request = ({ recorder }, extra) => recorder.device(this.device.account, name).tokenRequest({
            grant_type: "password",
            username: this.device.account.email,
            password: PASSWORD_HASH,
            scope: "api offline_access",
            client_id: "web",
            deviceType: "9",
            deviceIdentifier: id,
            deviceName: name,
            ...extra,
        });
        const { body } = await request(server);
        const twoFactorToken = JSON.stringify(this.keys[name].sign(body.TwoFactorProviders2[WEBAUTHN]));
        return (to = server) => request(to, { twoFactorProvider: WEBAUTHN, twoFactorToken });
    }

    // Changes the row behind the back of the server, without changing what it says
    touch() {
        return this.proxy.query(`UPDATE twofactor SET data = data || ' ' FROM users
            WHERE users.uuid = user_uuid AND email = '${this.device.account.email}' AND atype = ${WEBAUTHN}`);
    }

    // The signatures of each key that the server counted. A registration is the first.
    async counters() {
        const rows = await this.proxy.query(`SELECT data FROM twofactor JOIN users ON users.uuid = user_uuid
            WHERE email = '${this.device.account.email}' AND atype = ${WEBAUTHN}`);
        return Object.fromEntries(rows.flatMap(([data]) => JSON.parse(data)).map(({ name, credential }) => [name, credential.cred.counter]));
    }
}

const statusesOf = (answers) => answers.map(({ status }) => status);

describe("requests at the same time that change the security keys of an account", { ...needsPostgres, concurrency: 4 }, () => {
    const ready = needsPostgres.skip ? undefined : migrate();

    for (const count of [1, 2]) {
        // `servers` are the one of the first request and that of the second
        const scenario = (name, keys, run) => test(`${name}, on ${count} server${count > 1 ? "s" : ""}`, async (t) => {
            await ready;
            const started = await Promise.all(Array.from({ length: count }, () => startThroughProxy(ENV)));
            t.after(() => Promise.all(started.map(({ stop }) => stop())));
            const servers = [started[0], started.at(-1)];
            await run(await Account.create(started[0], ...keys), ...servers);
        });

        // Both have read the keys before either stores them
        const twoLogins = async (account, [one, other], [first, second]) => {
            const releaseFirst = await hold(one, STORES_KEYS, await account.login(one, first));
            const releaseSecond = await hold(other, STORES_KEYS, await account.login(other, second));
            return [releaseFirst, releaseSecond];
        };

        scenario("two logins with one key, stored in their order", ["a"], async (account, ...servers) => {
            const [releaseFirst, releaseSecond] = await twoLogins(account, servers, ["a", "a"]);
            const statuses = statusesOf([await releaseFirst(), await releaseSecond()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { a: 3 } });
        });

        // The counter has passed the signature of the first by then, which is how a copied key looks too
        scenario("two logins with one key, stored the other way around", ["a"], async (account, ...servers) => {
            const [releaseFirst, releaseSecond] = await twoLogins(account, servers, ["a", "a"]);
            const statuses = statusesOf([await releaseSecond(), await releaseFirst()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 400], counters: { a: 3 } });
        });

        scenario("two logins with two keys", ["a", "b"], async (account, ...servers) => {
            const [releaseFirst, releaseSecond] = await twoLogins(account, servers, ["a", "b"]);
            const statuses = statusesOf([await releaseFirst(), await releaseSecond()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { a: 2, b: 2 } });
        });

        scenario("a login with a key and one with a copy of it", ["a"], async (account, one, other) => {
            const copy = account.keys.a.copy();
            const releaseFirst = await hold(one, STORES_KEYS, await account.login(one, "a"));
            account.keys.a = copy;
            const releaseSecond = await hold(other, STORES_KEYS, await account.login(other, "a"));
            const statuses = statusesOf([await releaseFirst(), await releaseSecond()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 400], counters: { a: 2 } });
        });

        // Both have read the challenge before either takes it
        scenario("one signature sent twice", ["a"], async (account, one, other) => {
            const send = await account.login(one, "a");
            const releaseFirst = await hold(one, TAKES_CHALLENGE, send);
            const releaseSecond = await hold(other, TAKES_CHALLENGE, () => send(other));
            const statuses = statusesOf([await releaseFirst(), await releaseSecond()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 400], counters: { a: 2 } });
        });

        scenario("a login while its key is removed", ["a", "b"], async (account, one, other) => {
            const release = await hold(other, STORES_KEYS, await account.login(other, "a"));
            const statuses = statusesOf([await (await account.removal("a"))(), await release()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 400], counters: { b: 1 } });
        });

        scenario("a login while another key is removed", ["a", "b"], async (account, one, other) => {
            const release = await hold(other, STORES_KEYS, await account.login(other, "a"));
            const statuses = statusesOf([await (await account.removal("b"))(), await release()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { a: 2 } });
        });

        // Something else changes the row each time. Only requests of the account itself can, each with a second factor.
        scenario("a login that never finds the keys as it read them", ["a", "b"], async (account, one, other) => {
            let release = await hold(other, STORES_KEYS, await account.login(other, "a"));
            for (let i = 1; i < MAX_TRIES; i++) {
                await account.touch();
                release = await hold(other, STORES_KEYS, release);
            }
            await account.touch();
            const { status, body } = await release();
            assert.deepEqual([status, body.message], [400, "The Webauthn keys of the account kept changing"]);
            assert.deepEqual(await account.counters(), { a: 1, b: 1 });
        });

        // Neither is a reason to refuse the key. The client has to know that it can try again.
        for (const [name, statement] of [["read", /^SELECT .* FROM "twofactor" WHERE/s], ["stored", STORES_KEYS]]) {
            scenario(`a login whose keys can't be ${name}`, ["a"], async (account, one, other) => {
                const release = await hold(other, TAKES_CHALLENGE, await account.login(other, "a"));
                const fault = other.proxy.interrupt("fail", statement);
                const { status, body } = await release();
                assert.deepEqual([fault.fired, status, body], [true, 503, { error: "temporarily_unavailable" }]);
                assert.deepEqual(await account.counters(), { a: 1 });
            });
        }

        // The removal was confirmed for the keys that there were, so it has to be confirmed again
        scenario("a key is added before the last one is removed", ["a"], async (account, one) => {
            const added = await account.registration("c");
            const release = await hold(one, LOCKS_ACCOUNT, await account.removal("a"));
            const statuses = statusesOf([await added(), await release()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 400], counters: { a: 1, c: 1 } });
        });

        // Both have read the keys, and the removal has the lock
        const duringRemoval = async (account, server, name, releaseOther) => {
            const release = await hold(server, FORGETS_DEVICES, await account.removal(name));
            const other = releaseOther();
            assert.equal(await Promise.race([other, sleep(500, "waits")]), "waits");
            return statusesOf([await release(), await other]);
        };

        scenario("the last key is removed while another is added", ["a"], async (account, one) => {
            const release = await hold(one, STORES_KEYS, await account.registration("c"));
            const statuses = await duringRemoval(account, one, "a", release);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { c: 1 } });
        });

        scenario("a key is removed while another logs in", ["a", "b"], async (account, one, other) => {
            const release = await hold(other, STORES_KEYS, await account.login(other, "a"));
            const statuses = await duringRemoval(account, one, "b", release);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { a: 2 } });
        });

        scenario("a key is added while another logs in", ["a", "b"], async (account, one, other) => {
            const login = await account.login(other, "a");
            const release = await hold(one, STORES_KEYS, await account.registration("c"));
            const statuses = statusesOf([await login(), await release()]);
            assert.deepEqual({ statuses, counters: await account.counters() }, { statuses: [200, 200], counters: { a: 2, b: 1, c: 1 } });
        });
    }
});
