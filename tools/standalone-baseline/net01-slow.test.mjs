// Slow on purpose: a raw socket does not automatically answer WebSocket Ping frames.
import assert from "node:assert/strict";
import { connect } from "node:net";
import { test } from "node:test";
import { EXTERNAL_URL, Server } from "./lib.mjs";

test("NET-01 silent anonymous socket is closed", { skip: EXTERNAL_URL || process.env.VW_NET01_SLOW !== "1" }, async (t) => {
    const server = await Server.start();
    const socket = connect(server.port, "127.0.0.1");
    const timeout = setTimeout(() => socket.destroy(new Error("silent socket did not close")), 65_000);
    let pongTimer;
    try {
        const result = await new Promise((resolve, reject) => {
            let upgraded = false;
            let pongAt;
            let pending = Buffer.alloc(0);
            const pings = [];
            socket.on("connect", () => socket.write(`GET /notifications/anonymous-hub?token=slow HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: MDEyMzQ1Njc4OWFiY2RlZg==\r\n\r\n`));
            socket.on("data", (chunk) => {
                pending = Buffer.concat([pending, chunk]);
                if (!upgraded) {
                    const headersEnd = pending.indexOf("\r\n\r\n");
                    if (headersEnd === -1) return;
                    if (!pending.toString("ascii", 0, headersEnd).startsWith("HTTP/1.1 101 ")) {
                        return reject(new Error("upgrade failed"));
                    }
                    upgraded = true;
                    pending = pending.subarray(headersEnd + 4);
                }
                while (pending.length >= 2) {
                    const [opcode, length] = pending;
                    if (opcode !== 0x89 || length > 125) return reject(new Error("expected an unmasked WebSocket Ping"));
                    if (pending.length < 2 + length) break;
                    pending = pending.subarray(2 + length);
                    pings.push(performance.now());
                    if (pings.length === 1) {
                        // Reset silence 10 s after tick 0. At tick 45 s the client has been silent
                        // for about 35 s, strictly between the baseline and mutated timeouts.
                        pongTimer = setTimeout(() => {
                            pongAt = performance.now();
                            socket.write(Buffer.from([0x8a, 0x80, 0, 0, 0, 0]));
                        }, 10_000);
                    }
                }
            });
            socket.on("end", () => resolve({ closedAt: performance.now(), pongAt, pings }));
            socket.on("error", reject);
        });
        const silence = result.closedAt - result.pongAt;
        const gaps = result.pings.slice(1).map((pingAt, i) => Math.round(pingAt - result.pings[i]));
        t.diagnostic(`Ping gaps (ms): ${gaps.join(", ")}. Close after Pong (ms): ${Math.round(silence)}.`);
        assert.ok(silence >= 32_000 && silence <= 38_000, `silent socket closed after ${Math.round(silence)} ms; expected 32000–38000 ms`);
        assert.equal(result.pings.length, 3, "Ping at ticks 0, 15 and 30 s before closing at tick 45 s");
        for (const gap of gaps) assert.ok(gap >= 13_000 && gap <= 17_000, `Ping gap was ${gap} ms; expected 13000–17000 ms`);
    } finally {
        clearTimeout(timeout);
        clearTimeout(pongTimer);
        socket.destroy();
        await server.stop();
    }
});
