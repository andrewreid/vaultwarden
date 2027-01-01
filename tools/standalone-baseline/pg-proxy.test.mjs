// The numbers that the proxy of pg-proxy.mjs gives to connections. This needs no database.

import assert from "node:assert/strict";
import { once } from "node:events";
import { connect, createServer } from "node:net";
import { test } from "node:test";

import { PostgresProxy } from "./pg-proxy.mjs";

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
