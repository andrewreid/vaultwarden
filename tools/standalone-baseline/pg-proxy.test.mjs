// The numbers that the proxy of pg-proxy.mjs gives to connections. This needs no database.

import assert from "node:assert/strict";
import { once } from "node:events";
import { connect, createServer } from "node:net";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";

import { PostgresProxy } from "./pg-proxy.mjs";
import { until } from "./lib.mjs";

const SSL_REQUEST = Buffer.from([0, 0, 0, 8, 4, 210, 22, 47]);
const CANCEL_REQUEST = Buffer.from([0, 0, 0, 16, 4, 210, 22, 46, 0, 0, 0, 1, 0, 0, 0, 2]);
const STARTUP = Buffer.from([0, 0, 0, 9, 0, 3, 0, 0, 0]);
const QUERY = Buffer.from("Q\0\0\0\x0dSELECT 2\0", "latin1");
const TERMINATE = Buffer.from("X\0\0\0\x04", "latin1");

test("connections are numbered in the order that they start", { timeout: 10_000 }, async (t) => {
    const upstream = createServer().listen(0, "127.0.0.1");
    await once(upstream, "listening");
    const proxy = await PostgresProxy.start(`postgresql://user:password@127.0.0.1:${upstream.address().port}/database`);
    t.after(async () => {
        await proxy.stop();
        upstream.close();
    });
    // Returns once the proxy has accepted the connection
    const open = async () => {
        const accepted = once(upstream, "connection");
        const client = connect(Number(new URL(proxy.url).port), "127.0.0.1");
        const [server] = await accepted;
        return { client, server };
    };
    // Returns once it has passed the message on
    const send = async ({ client, server }, bytes) => {
        const passed = once(server, "data");
        client.write(bytes);
        assert.deepEqual((await passed)[0], bytes);
    };

    const events = await proxy.record(async () => {
        const [first, second, unused, cancel] = [await open(), await open(), await open(), await open()];
        // Neither of these starts
        unused.client.write(SSL_REQUEST);
        assert.equal(String((await once(unused.client, "data"))[0]), "N");
        unused.client.destroy();
        await once(unused.server, "close");
        await send(cancel, CANCEL_REQUEST);

        await send(second, STARTUP);
        await send(first, STARTUP);
        await send(first, QUERY);
        await send(second, TERMINATE);
    }, { connections: true });
    assert.deepEqual(events.map(({ kind, connection }) => `${connection} ${kind}`), ["1 connect", "2 connect", "2 execute", "1 disconnect"]);
});

test("hold-after withholds a completed COMMIT answer until released", { timeout: 10_000 }, async (t) => {
    const upstream = createServer().listen(0, "127.0.0.1");
    await once(upstream, "listening");
    const proxy = await PostgresProxy.start(`postgresql://user:password@127.0.0.1:${upstream.address().port}/database`);
    t.after(async () => {
        await proxy.stop();
        upstream.close();
    });
    const accepted = once(upstream, "connection");
    const client = connect(Number(new URL(proxy.url).port), "127.0.0.1");
    const [server] = await accepted;
    const startup = once(server, "data");
    client.write(STARTUP);
    assert.deepEqual((await startup)[0], STARTUP);
    const received = [];
    client.on("data", (bytes) => received.push(bytes));
    const fault = proxy.interrupt("hold-after", /^COMMIT$/);
    const query = once(server, "data");
    client.write(Buffer.from("Q\0\0\0\x0bCOMMIT\0", "latin1"));
    assert.equal((await query)[0].subarray(5).toString(), "COMMIT\0");
    const answer = Buffer.from("C\0\0\0\x0bCOMMIT\0Z\0\0\0\x05I", "latin1");
    server.write(answer);
    await fault.held;
    assert.equal(fault.completed, "COMMIT");
    await delay(50);
    assert.equal(received.length, 0, "the client cannot resume after the committed effect");
    proxy.clear();
    await until("released COMMIT answer", () => Buffer.concat(received).length === answer.length);
    assert.deepEqual(Buffer.concat(received), answer, "release preserves the exact PostgreSQL response");
});

test("hold-both separates pre-commit sync from the durable reply boundary", { timeout: 10_000 }, async (t) => {
    const upstream = createServer().listen(0, "127.0.0.1");
    await once(upstream, "listening");
    const proxy = await PostgresProxy.start(`postgresql://user:password@127.0.0.1:${upstream.address().port}/database`);
    t.after(async () => {
        await proxy.stop();
        upstream.close();
    });
    const accepted = once(upstream, "connection");
    const client = connect(Number(new URL(proxy.url).port), "127.0.0.1");
    const [server] = await accepted;
    const startup = once(server, "data");
    client.write(STARTUP);
    assert.deepEqual((await startup)[0], STARTUP);
    const received = [];
    client.on("data", (bytes) => received.push(bytes));
    const fault = proxy.interrupt("hold-both", /^COMMIT$/);
    let forwarded = false;
    const query = once(server, "data").then((result) => {forwarded = true; return result;});
    client.write(Buffer.from("Q\0\0\0\x0bCOMMIT\0", "latin1"));
    await fault.held;
    await delay(50);
    assert.equal(forwarded,false,"COMMIT has not reached PostgreSQL");
    fault.release();
    assert.equal((await query)[0].subarray(5).toString(), "COMMIT\0");
    const answer = Buffer.from("C\0\0\0\x0bCOMMIT\0Z\0\0\0\x05I", "latin1");
    server.write(answer);
    await fault.afterHeld;
    assert.equal(fault.completed, "COMMIT");
    await delay(50);
    assert.equal(received.length, 0, "the client cannot resume after the committed effect");
    proxy.clear();
    await until("released COMMIT answer", () => Buffer.concat(received).length === answer.length);
    assert.deepEqual(Buffer.concat(received), answer, "release preserves the exact PostgreSQL response");
});
