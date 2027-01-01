import assert from "node:assert/strict";
import { test } from "node:test";

import { exercisePush, pushSkip } from "./bus-01-scenario.mjs";
import { clientFrame, handshakeFrame, openSocket } from "./bus-01-socket.mjs";
import { EXTERNAL_URL, matchesExpected, sharedServer, until } from "./lib.mjs";

const server = sharedServer();

test("BUS-02 push submissions with WebSockets disabled", { skip: pushSkip, timeout: 110_000 },
    (t) => exercisePush(t, false));

test("BUS-02 socket write deadline", {
    skip: EXTERNAL_URL ? "requires the local server log" :
        process.env.VW_BASELINE_BUS_SLOW !== "1" ? "set VW_BASELINE_BUS_SLOW=1 to exercise the 30 second deadline" : false,
    timeout: 55_000,
}, async (t) => {
    const origin = await server();
    const { status, socket, head } = await openSocket(t, `${origin.url}/notifications/anonymous-hub?token=write-deadline`);
    assert.equal(status, 101);
    let initial = head;
    let closed = false;
    const handshake = Buffer.from("82037b7d1e", "hex");
    socket.on("error", (error) => {
        // The server closes with unread client data when its write expires.
        if (!["EPIPE", "ECONNRESET"].includes(error.code)) throw error;
    });
    socket.once("close", () => { closed = true; });
    const readHandshake = (chunk) => {
        initial = Buffer.concat([initial, chunk]);
        if (initial.includes(handshake)) socket.pause();
    };
    socket.on("data", readHandshake);
    socket.write(handshakeFrame());
    await until("the non-reading client receives its handshake", () => initial.includes(handshake), 2_000);
    socket.pause();
    socket.off("data", readHandshake);

    // With the read side paused, echoes fill the loopback send buffer. Only a blocked write emits this log.
    const frame = clientFrame(0x82, Buffer.alloc(1024 * 1024));
    const logStart = origin.log.length;
    const started = performance.now();
    for (let i = 0; i < 40; i++) socket.write(frame);
    const log = await until("the server reaches the socket write deadline", () =>
        origin.log.slice(logStart).match(/\[vaultwarden::api::notifications\]\[WARN\] Closing WS connection that stopped reading/),
    36_000);
    const elapsed = performance.now() - started;
    assert.ok(elapsed >= 28_000 && elapsed <= 36_000, `write deadline after ${elapsed}ms`);
    matchesExpected(t, "bus-02.write-deadline", { log: log[0] });
    socket.resume();
    await until("the socket closes after the write deadline", () => closed, 5_000);
});
