// Slow on purpose: a raw socket does not automatically answer WebSocket Ping frames.
import assert from "node:assert/strict";
import { connect } from "node:net";
import { test } from "node:test";
import { EXTERNAL_URL, Server } from "./lib.mjs";

test("NET-01 silent anonymous socket is closed", { skip: EXTERNAL_URL && "needs a local server" }, async () => {
    const server = await Server.start();
    const socket = connect(server.port, "127.0.0.1");
    const timeout = setTimeout(() => socket.destroy(new Error("silent socket did not close")), 55_000);
    try {
        const result = await new Promise((resolve, reject) => {
            let response = Buffer.alloc(0);
            let upgradedAt;
            socket.on("connect", () => socket.write(`GET /notifications/anonymous-hub?token=slow HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: MDEyMzQ1Njc4OWFiY2RlZg==\r\n\r\n`));
            socket.on("data", (chunk) => {
                if (upgradedAt) return;
                response = Buffer.concat([response, chunk]);
                if (response.includes("\r\n\r\n")) {
                    if (!response.toString().startsWith("HTTP/1.1 101")) return reject(new Error("upgrade failed"));
                    upgradedAt = Date.now();
                }
            });
            socket.on("end", () => resolve(upgradedAt && Date.now() - upgradedAt));
            socket.on("error", reject);
        });
        assert.ok(result >= 29_000 && result <= 50_000, `silent socket closed after ${result} ms`);
    } finally {
        clearTimeout(timeout);
        socket.destroy();
        await server.stop();
    }
});
