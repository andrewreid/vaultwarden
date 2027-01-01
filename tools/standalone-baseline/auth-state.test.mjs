// The store for the state that an authentication keeps between its steps. See docs/ha/IAM-03-authentication-state-store.md.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";

import { Authenticator, Mailbox } from "./authenticators.mjs";
import { emptyDatabase } from "./database.mjs";
import { expectUnavailable } from "./iam04-client.mjs";
import { PASSWORD_HASH, signUp } from "./lib.mjs";
import { migrate, needsPostgres, startThroughProxy } from "./through-proxy.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;
const TEST_BIN = process.env.VW_BASELINE_TEST_BIN;
const skip = (!DATABASE_URL && "cargo test runs it on SQLite") || (!TEST_BIN && "needs VW_BASELINE_TEST_BIN");

// Its contract, on each database server. The unit tests of the same build check it, as this is what no client can: two
// processes that use one challenge at the same time. `cargo test` runs it on SQLite.
//
// It has a database of its own, as it leaves pending second factors behind, which the jobs of a server send mails about.
test("the authentication state store", { skip }, async (t) => {
    const folder = mkdtempSync(join(tmpdir(), "vw-baseline-auth-state-"));
    t.after(() => rmSync(folder, { recursive: true, force: true }));
    const { stdout } = await promisify(execFile)(TEST_BIN, ["--ignored", "--exact", "auth::state::tests::sql_store_on_a_database"], {
        cwd: folder,
        timeout: 100_000,
        // No mail is sent, but it has to be possible for the pending second factors to be recorded
        env: { ...process.env, DATABASE_URL: await emptyDatabase(t), DATA_FOLDER: folder, SMTP_HOST: "127.0.0.1", SMTP_FROM: "vaultwarden@baseline.example" },
    });
    assert.match(stdout, /1 passed; 0 failed/);
});

const secret = { masterPasswordHash: PASSWORD_HASH };
const EMAIL = 1;
const WEBAUTHN = 7;

test("a challenge that can't be read is an outage, and still works after it", needsPostgres, async (t) => {
    await migrate();
    const mailbox = await Mailbox.open();
    t.after(() => mailbox.close());
    const DOMAIN = "http://localhost";
    const { proxy, recorder, stop } = await startThroughProxy({ ...mailbox.env, DOMAIN });
    t.after(stop);

    // The lookup of one row by its type, which for a login is the challenge. `skip` is for those that come before it.
    async function unavailable(operation, request, skip = 0) {
        const fault = proxy.interrupt("fail", /^SELECT .* FROM "twofactor" WHERE .*"atype" =/s, { skip });
        try {
            expectUnavailable(await request(), operation);
        } finally {
            proxy.clear();
        }
        assert.ok(fault.fired, operation);
    }
    const passes = ({ status, body }) => assert.equal(status, 200, JSON.stringify(body));
    const refused = ({ status, body }, message) => {
        assert.equal(status, 400, JSON.stringify(body));
        assert.match(body.message, message);
    };
    const login = (device, provider, code) => device.tokenRequest({
        grant_type: "password", username: device.account.email, password: PASSWORD_HASH, scope: "api offline_access",
        client_id: "web", deviceType: "9", deviceIdentifier: device.id, deviceName: device.name,
        ...(provider && { twoFactorProvider: provider, twoFactorToken: code }),
    });

    const alice = await signUp(recorder, "webauthn");
    const key = new Authenticator(DOMAIN);
    const { userVerificationToken } = await alice.ok("POST", "/api/two-factor/get-webauthn", secret);
    const { options } = await alice.ok("POST", "/api/two-factor/get-webauthn-challenge", { userVerificationToken });
    const registration = { id: 1, name: "synthetic key", deviceResponse: key.register(options), userVerificationToken };
    const register = () => alice.call("PUT", "/api/two-factor/webauthn", registration);
    // After the keys that the account has
    await unavailable("WebAuthn registration", register, 1);
    passes(await register());

    const { body: asked } = await login(alice);
    const answer = JSON.stringify(key.sign(asked.TwoFactorProviders2[WEBAUTHN]));
    await unavailable("WebAuthn login", () => login(alice, WEBAUTHN, answer));
    passes(await login(alice, WEBAUTHN, answer));
    refused(await login(alice, WEBAUTHN, answer), /^Can't recover login challenge$/);

    const bob = await signUp(recorder, "email");
    const { email } = bob.account;
    const setup = await bob.ok("POST", "/api/two-factor/get-email", secret);
    await bob.ok("POST", "/api/two-factor/send-email", { email, userVerificationToken: setup.userVerificationToken });
    const token = await mailbox.code(email);
    await bob.ok("PUT", "/api/two-factor/email", { email, token, userVerificationToken: setup.userVerificationToken });
    const send = () => bob.call("POST", "/api/two-factor/send-email-login", { email, deviceIdentifier: bob.id, ...secret });
    await unavailable("sending a code by email", send);
    passes(await send());
    const code = await mailbox.code(email);
    await unavailable("code by email", () => login(bob, EMAIL, code));
    passes(await login(bob, EMAIL, code));
    refused(await login(bob, EMAIL, code), /^No token available!/);

    const carol = await signUp(recorder, "otp");
    const request = () => carol.call("POST", "/api/accounts/request-otp");
    await unavailable("requesting a code for a protected action", request);
    passes(await request());
    const OTP = await mailbox.code(carol.account.email);
    // Whoever can't be told to wait doesn't get another code either
    await unavailable("requesting another code for a protected action", request);
    refused(await request(), /^Please wait/);
    const verify = () => carol.call("POST", "/api/accounts/verify-otp", { OTP });
    await unavailable("code for a protected action", verify);
    passes(await verify());
    refused(await verify(), /^Protected action token not found/);
});
