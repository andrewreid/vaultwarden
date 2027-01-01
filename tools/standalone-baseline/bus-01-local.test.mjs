import assert from "node:assert/strict";
import { test } from "node:test";

import { encrypted, EXTERNAL_URL, Recorder, sharedServer, signUp, until } from "./lib.mjs";
import { clientFrame, handshakeFrame, openSocket } from "./bus-01-socket.mjs";

const server = sharedServer();

test("BUS-01 stalled socket is evicted without delaying writes", {
    skip: EXTERNAL_URL && "requires the local server log",
    timeout: 35_000,
}, async (t) => {
    const origin = await server();
    const writer = await signUp(new Recorder(origin), "stall");
    const reader = await writer.hub(t);
    const { status, socket, head } = await openSocket(t, `${origin.url}/notifications/hub?access_token=${writer.token}`);
    assert.equal(status, 101);
    let closed = false;
    let error;
    let initial = head;
    const handshake = Buffer.from("82037b7d1e", "hex");
    socket.on("error", (err) => { error = err; });
    socket.once("close", () => { closed = true; });
    const readHandshake = (chunk) => {
        initial = Buffer.concat([initial, chunk]);
        if (initial.includes(handshake)) socket.pause();
    };
    socket.on("data", readHandshake);
    socket.write(handshakeFrame());
    await until("the stalled client receives its handshake", () => initial.includes(handshake), 2_000);
    socket.pause();
    socket.off("data", readHandshake);

    // The server echoes these frames. Its outbound buffer fills while this client stops reading,
    // so later notification writes exercise the server's bounded per-connection queue.
    const payload = Buffer.alloc(1024 * 1024);
    for (let i = 0; i < 40; i++) socket.write(clientFrame(0x82, payload));

    const logStart = origin.log.length;
    const count = 130;
    const expected = [];
    const recent = [];
    const receiveAll = async () => {
        for (let i = 0; i < count; i++) {
            const frame = await reader.next(5_000);
            assert.equal(frame[4][0].Type, 7);
            recent.push(frame[4][0].Payload.Id);
        }
    };
    const writeAll = async () => {
        for (let i = 0; i < count; i++) {
            const started = performance.now();
            const { id } = await writer.ok("POST", "/api/folders", { name: encrypted(`stall ${i}`) }, {
                signal: AbortSignal.timeout(2_000),
            });
            assert.ok(performance.now() - started < 2_000, `folder write ${i} exceeded 2s`);
            expected.push(id);
        }
    };
    await Promise.all([receiveAll(), writeAll()]);
    assert.deepEqual(recent, expected, "the healthy socket received every folder event in order");
    const drops = origin.log.slice(logStart).match(
        /\[vaultwarden::api::notifications\]\[WARN\] Dropping 1 WS connection\(s\) of user/g,
    ) ?? [];
    assert.equal(drops.length, 1, "the server evicted the full subscriber exactly once");
    assert.equal(closed, false, "the blocked socket was still open at eviction");
    if (error) throw error;
    socket.resume();
    await until("the evicted socket closes when its writer can drain", () => closed, 5_000);
    // The peer may close with unread client writes still pending after its send queue is removed.
    if (error && error.code !== "EPIPE" && error.code !== "ECONNRESET") throw error;
});

test("BUS-01 anonymous slots are per address and released", {
    skip: EXTERNAL_URL && "requires the local trusted-proxy boundary",
    timeout: 15_000,
}, async (t) => {
    const origin = await server();
    const probe = (address, token = crypto.randomUUID()) =>
        openSocket(t, `${origin.url}/notifications/anonymous-hub?token=${token}`, { "X-Real-IP": address });
    const first = "192.0.2.41";
    const second = "192.0.2.42";
    const slots = await Promise.all(Array.from({ length: 25 }, () => probe(first)));
    assert.ok(slots.every(({ status }) => status === 101), "all 25 slots are available");
    assert.equal((await probe(first)).status, 429, "another request ID on a full address is rejected");
    const other = await probe(second);
    assert.equal(other.status, 101, "a different address has its own capacity");
    slots[0].socket.destroy();
    const replacement = await until("the disconnected socket releases its slot", async () => {
        const connection = await probe(first);
        if (connection.status === 429) return false;
        assert.equal(connection.status, 101);
        return connection;
    }, 3_000);
    assert.equal((await probe(first)).status, 429, "one slot was released");
    replacement.socket.destroy();
    other.socket.destroy();
});
