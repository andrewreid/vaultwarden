import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import http from "node:http";
import https from "node:https";
import { test } from "node:test";

import { decodeMessage, matchesExpected, Recorder, sharedServer, signUp, until } from "./lib.mjs";

const server = sharedServer();

function handshakeFrame() {
    const payload = Buffer.from('{"protocol":"messagepack","version":1}\x1e');
    const mask = randomBytes(4);
    const masked = payload.map((byte, index) => byte ^ mask[index % 4]);
    return Buffer.concat([Buffer.from([0x81, 0x80 | payload.length]), mask, masked]);
}

// Node's WebSocket automatically responds to pings. Use an HTTP upgrade and read small server frames directly,
// leaving the socket open and never sending a Pong (or any application frame after the handshake).
function silentSocket(t, url) {
    const send = url.startsWith("https:") ? https.request : http.request;
    return new Promise((resolve, reject) => {
        const request = send(url, {
            agent: false,
            signal: AbortSignal.timeout(15_000),
            headers: {
                Connection: "Upgrade",
                Upgrade: "websocket",
                "Sec-WebSocket-Version": "13",
                "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
            },
        });
        request.on("response", (response) => {
            response.destroy();
            reject(new Error(`Expected WebSocket upgrade, got ${response.statusCode}`));
        });
        request.on("error", reject);
        request.on("upgrade", (_response, socket, head) => {
            t.after(() => socket.destroy());
            const state = { frames: [], started: performance.now() };
            let pending = Buffer.alloc(0);
            const read = (chunk) => {
                pending = Buffer.concat([pending, chunk]);
                while (pending.length >= 2) {
                    const [headerByte, length] = pending;
                    if (![0x82, 0x88, 0x89].includes(headerByte) || length > 125) {
                        state.error = new Error(`Unexpected server WebSocket frame: ${pending.toString("hex")}`);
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
            resolve(state);
        });
        request.end();
    });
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
        await until("server closes the silent WebSocket", () => {
            if (stream.error) throw stream.error;
            return stream.closed;
        }, 50_000);
        const handshake = stream.frames.filter(({ headerByte }) => headerByte === 0x82);
        assert.equal(handshake.length, 1);
        const pings = stream.frames.filter(({ headerByte }) => headerByte === 0x89);
        assert.ok([2, 3].includes(pings.length), `expected two or three pings, got ${pings.length}`);
        assert.ok(pings[0].at - stream.started < 3_000, "the first control ping is immediate");
        for (const [index, ping] of pings.entries()) {
            assert.equal(ping.hex, pings[0].hex, "every ping carries the same payload");
            if (index === 0) continue;
            const interval = ping.at - pings[index - 1].at;
            assert.ok(13_000 <= interval && interval <= 17_000, `expected 15s ping interval, got ${interval}ms`);
        }
        const elapsed = stream.closed - handshake[0].at;
        assert.ok(29_000 <= elapsed && elapsed <= 47_000, `expected closure after 30–45s of silence, got ${elapsed}ms`);
        return {
            handshake: { headerByte: handshake[0].headerByte, hex: handshake[0].hex },
            ping: { headerByte: pings[0].headerByte, hex: pings[0].hex, decoded: decodeMessage(Buffer.from(pings[0].hex, "hex")) },
            closeFrames: stream.frames.filter(({ headerByte }) => headerByte === 0x88).map(({ hex }) => hex),
        };
    }));
    matchesExpected(t, "bus-01.silent", { authenticated: result[0], anonymous: result[1] });
});
