// A port is free when it is picked, but not held until the server binds it. A stand-in for the server shows what the
// harness then does, without a build.

import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { createServer } from "node:http";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";

const folder = mkdtempSync(join(tmpdir(), "vw-baseline-port-"));
after(() => rmSync(folder, { recursive: true, force: true }));

// Binds late, as a server that has migrations to run, and reports what the server reports
const binary = join(folder, "server.cjs");
writeFileSync(binary, `#!${process.execPath}
const server = require("node:http").createServer((request, response) => response.end("own"));
server.on("error", () => {
    console.error('Error: Rocket.\\n        message: "Address already in use",');
    process.exit(1);
});
setTimeout(() => server.listen(Number(process.env.ROCKET_PORT), "127.0.0.1",
    () => console.log("[start][INFO] Rocket has launched from " + process.env.DOMAIN)), 500);
`);
chmodSync(binary, 0o700);
process.env.VW_BASELINE_BIN = binary;
delete process.env.VW_BASELINE_URL;

// The next ports that are picked
const picked = [];
const address = net.Server.prototype.address;
net.Server.prototype.address = function () {
    const real = address.call(this);
    return picked.length ? { ...real, port: picked.shift() } : real;
};
syncBuiltinESMExports();
const { Server } = await import("../lib.mjs");

test("a server whose port is taken starts on another one, and isn't mistaken for what has it", async (t) => {
    // Answers everything, as another server does
    const other = createServer((request, response) => response.end("other"));
    await new Promise((resolve) => other.listen(0, "127.0.0.1", resolve));
    t.after(() => other.close());
    const { port } = address.call(other);

    picked.push(port);
    const server = await Server.start();
    t.after(() => server.stop());

    assert.notEqual(server.port, port);
    assert.equal(await (await fetch(`${server.url}/alive`)).text(), "own");
});
