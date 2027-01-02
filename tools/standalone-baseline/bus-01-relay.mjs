import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:https";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { until } from "./lib.mjs";

export async function startRelay(t) {
    const directory = mkdtempSync(join(tmpdir(), "vw-bus-relay-"));
    t.after(() => rmSync(directory, { recursive: true, force: true }));
    const openssl = (...args) => execFileSync("openssl", args, { cwd: directory, timeout: 10_000, stdio: "pipe" });
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
        "-days", "1", "-subj", "/CN=Vaultwarden BUS fixture CA", "-keyout", "ca.key", "-out", "ca.pem",
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign");
    openssl("req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
        "-subj", "/CN=127.0.0.1", "-keyout", "relay.key", "-out", "relay.csr");
    writeFileSync(join(directory, "relay.ext"), "basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n");
    openssl("x509", "-req", "-in", "relay.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
        "-out", "relay.pem", "-days", "1", "-extfile", "relay.ext");

    const identity = [];
    const registrations = [];
    const submissions = [];
    const errors = [];
    const key = "synthetic installation key";
    const relay = createServer({
        key: readFileSync(join(directory, "relay.key")), cert: readFileSync(join(directory, "relay.pem")),
    }, async (req, res) => {
        try {
            const content = [];
            for await (const chunk of req) content.push(chunk);
            const raw = Buffer.concat(content).toString();
            const [label, endpoint] = req.url.match(/^\/(origin|peer)(\/.*)$/)?.slice(1) ?? [];
            assert.ok(label, `Unexpected relay URL ${req.url}`);
            assert.equal(req.method, "POST");
            if (endpoint === "/connect/token") {
                const body = Object.fromEntries(new URLSearchParams(raw));
                assert.deepEqual(body, {
                    grant_type: "client_credentials", scope: "api.push",
                    client_id: `installation.${label}`, client_secret: key,
                });
                identity.push(label);
                res.writeHead(200, { "Content-Type": "application/json" });
                res.end(JSON.stringify({ access_token: `synthetic-${label}`, expires_in: 3600 }));
                return;
            }
            assert.equal(req.headers.authorization, `Bearer synthetic-${label}`);
            assert.match(req.headers["content-type"], /^application\/json/);
            const body = JSON.parse(raw);
            if (endpoint === "/push/register") registrations.push({ process: label, body });
            else if (endpoint === "/push/send") submissions.push({ process: label, body });
            else throw new Error(`Unexpected relay endpoint ${endpoint}`);
            res.writeHead(200).end();
        } catch (error) {
            errors.push(error);
            res.writeHead(400).end();
        }
    });
    relay.requestTimeout = 10_000;
    await new Promise((resolve, reject) => relay.once("error", reject).listen(0, "127.0.0.1", resolve));
    t.after(() => new Promise((resolve) => {
        relay.close(resolve);
        relay.closeAllConnections();
    }));
    const address = `https://127.0.0.1:${relay.address().port}`;

    return {
        directory,
        registrations,
        submissions,
        config: (label) => ({
            PUSH_ENABLED: "true",
            PUSH_INSTALLATION_ID: label,
            PUSH_INSTALLATION_KEY: key,
            PUSH_IDENTITY_URI: `${address}/${label}`,
            PUSH_RELAY_URI: `${address}/${label}`,
            HTTP_REQUEST_BLOCK_NON_GLOBAL_IPS: "false",
            SSL_CERT_FILE: join(directory, "ca.pem"),
        }),
        // Some submissions are spawned. Bound the observation after all writes and expected arrivals, and keep
        // checking for duplicate or unexpected requests during that window. Relay arrival order is incidental.
        async collect(expected) {
            const verify = () => {
                assert.deepEqual(errors, []);
                assert.ok(submissions.length <= expected, `Unexpected push submissions: ${submissions.length}, wanted ${expected}`);
            };
            await until(`${expected} push submissions (received ${submissions.length} at last write)`, () => {
                verify();
                return submissions.length === expected;
            }, 5_000);
            const deadline = performance.now() + 500;
            await until("the relay observation window ends", () => {
                verify();
                return performance.now() >= deadline;
            }, 2_000);
            return { identity, registrations, submissions };
        },
    };
}
