import assert from "node:assert/strict";
import { test } from "node:test";

import { decodeMessage, matchesExpected, Recorder, sharedServer, signUp, until } from "./lib.mjs";

import { clientFrame, handshakeFrame, openSocket } from "./bus-01-socket.mjs";

const server = sharedServer();

async function silentSocket(t, url) {
    const { status, socket, head } = await openSocket(t, url);
    assert.equal(status, 101);
    const state = { frames: [], started: performance.now() };
    let pending = Buffer.alloc(0);
    const read = (chunk) => {
        pending = Buffer.concat([pending, chunk]);
        while (pending.length >= 2) {
            const [headerByte, length] = pending;
            if (![0x82, 0x88, 0x89].includes(headerByte) || length > 125) {
                state.error = new Error(`Unexpected WebSocket frame header ${headerByte}/${length}`);
                socket.destroy();
                return;
            }
            if (pending.length < length + 2) return;
            state.frames.push({ headerByte, hex: pending.subarray(2, length + 2).toString("hex"), at: performance.now() });
            pending = pending.subarray(length + 2);
        }
    };
    socket.on("data", read);
    socket.on("error", (error) => { state.error = error; });
    socket.once("close", () => { state.closed = performance.now(); });
    read(head);
    socket.write(handshakeFrame());

    // Phase the last inbound message between ticks. At tick 45 s the client has been
    // silent for about 33 s. A 16 s timeout closes on tick 30 and a 44 s timeout on tick 60.
    state.sendPong = async () => {
        await until("12 seconds after the first control ping", () => {
            if (state.error) throw state.error;
            const firstPing = state.frames.find(({ headerByte }) => headerByte === 0x89);
            return firstPing && performance.now() - firstPing.at >= 12_000;
        }, 17_000);
        const sent = performance.now();
        socket.write(clientFrame(0x8a));
        return sent;
    };
    return state;
}

test("BUS-01 slow: both hubs ping and close silent sockets", {
    skip: process.env.VW_BASELINE_BUS_SLOW !== "1" && "set VW_BASELINE_BUS_SLOW=1 (up to 50 seconds)",
    timeout: 75_000,
}, async (t) => {
    const origin = await server();
    const device = await signUp(new Recorder(origin), "silent");
    const prefix = `${origin.url}/notifications`;
    const streams = await Promise.all([
        silentSocket(t, `${prefix}/hub?access_token=${device.token}`),
        silentSocket(t, `${prefix}/anonymous-hub?token=${crypto.randomUUID()}`),
    ]);
    const result = await Promise.all(streams.map(async (stream) => {
        const pongAt = await stream.sendPong();
        await until("server closes the silent WebSocket", () => {
            if (stream.error) throw stream.error;
            return stream.closed;
        }, 52_000);
        const handshake = stream.frames.filter(({ headerByte }) => headerByte === 0x82);
        assert.equal(handshake.length, 1);
        const pings = stream.frames.filter(({ headerByte }) => headerByte === 0x89);
        assert.equal(pings.length, 3, "pings at ticks 0, 15 and 30 before closing at tick 45");
        assert.ok(pings[0].at - stream.started < 3_000, "the first control ping is immediate");
        for (const [index, ping] of pings.entries()) {
            assert.equal(ping.hex, pings[0].hex, "every ping carries the same payload");
            if (index === 0) continue;
            const interval = ping.at - pings[index - 1].at;
            assert.ok(13_000 <= interval && interval <= 17_000, `expected 15s ping interval, got ${interval}ms`);
        }
        const elapsed = stream.closed - pongAt;
        assert.ok(29_000 <= elapsed && elapsed <= 38_000, `expected closure 29–38s after the Pong, got ${elapsed}ms`);
        return {
            handshake: { headerByte: handshake[0].headerByte, hex: handshake[0].hex },
            ping: { headerByte: pings[0].headerByte, hex: pings[0].hex, decoded: decodeMessage(Buffer.from(pings[0].hex, "hex")) },
            closeFrames: stream.frames.filter(({ headerByte }) => headerByte === 0x88).map(({ hex }) => hex),
        };
    }));
    matchesExpected(t, "bus-01.silent", { authenticated: result[0], anonymous: result[1] });
});
