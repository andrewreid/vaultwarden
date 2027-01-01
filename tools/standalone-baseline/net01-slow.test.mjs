// Slow on purpose: a raw socket does not automatically answer WebSocket Ping frames.
import assert from "node:assert/strict";
import { connect } from "node:net";
import { test } from "node:test";
import { EXTERNAL_URL, Server } from "./lib.mjs";

test("NET-01 silent anonymous socket is closed", { skip: EXTERNAL_URL || process.env.VW_NET01_SLOW !== "1" }, async () => {
    const server = await Server.start();
    const socket = connect(server.port, "127.0.0.1");
    const timeout = setTimeout(() => socket.destroy(new Error("silent socket did not close")), 65_000);
    try {
        const result = await new Promise((resolve, reject) => {
            let response = Buffer.alloc(0);
            let upgradedAt;
            let lastSent;
            let pending = Buffer.alloc(0);
            const pings = [];
            socket.on("connect", () => socket.write(`GET /notifications/anonymous-hub?token=slow HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: MDEyMzQ1Njc4OWFiY2RlZg==\r\n\r\n`));
            socket.on("data", (chunk) => {
                if (upgradedAt) {
                    pending = Buffer.concat([pending, chunk]);
                    while (pending.length >= 2 && pending.length >= 2 + pending[1]) {
                        const length = pending[1];
                        if ((pending[0] & 15) === 9) pings.push(Date.now());
                        pending = pending.subarray(2 + length);
                    }
                    return;
                }
                response = Buffer.concat([response, chunk]);
                if (response.includes("\r\n\r\n")) {
                    if (!response.toString().startsWith("HTTP/1.1 101")) return reject(new Error("upgrade failed"));
                    upgradedAt = Date.now();
                    // Send one masked pong between ticks, then stay silent. This makes a 40 s timeout
                    // wait for an additional tick, while the 30 s baseline closes at the next one.
                    setTimeout(() => { lastSent = Date.now(); socket.write(Buffer.from([0x8a, 0x80, 0, 0, 0, 0])); }, 12_000).unref();
                }
            });
            socket.on("end", () => resolve({ elapsed: lastSent && Date.now() - lastSent, pings }));
            socket.on("error", reject);
        });
        assert.ok(result.elapsed >= 29_000 && result.elapsed < 38_000, `silent socket closed after ${result.elapsed} ms`);
        assert.ok(result.pings.length >= 2, "two periodic pings");
        assert.ok(result.pings[1] - result.pings[0] >= 13_000 && result.pings[1] - result.pings[0] <= 17_000, "15 second ping cadence");
    } finally {
        clearTimeout(timeout);
        socket.destroy();
        await server.stop();
    }
});
