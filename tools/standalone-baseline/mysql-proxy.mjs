// Sits between a vaultwarden process and MySQL or MariaDB, and cuts a connection at a chosen statement: what pg-proxy.mjs
// is for PostgreSQL, with only what rotation.test.mjs needs.
//
// The client waits for the answer to each command, so the next thing that the server sends belongs to that command.

import { connect, createServer } from "node:net";

const COM_QUERY = 0x03;
const COM_STMT_PREPARE = 0x16;
const COM_STMT_EXECUTE = 0x17;
const CLIENT_SSL = 0x0800;

// Calls `handle(payload, sequence, bytes)` for each whole packet of a stream
function packetReader(handle) {
    let pending = Buffer.alloc(0);
    return (data) => {
        pending = Buffer.concat([pending, data]);
        while (pending.length >= 4 && pending.length >= 4 + pending.readUIntLE(0, 3)) {
            const bytes = pending.subarray(0, 4 + pending.readUIntLE(0, 3));
            pending = pending.subarray(bytes.length);
            handle(bytes.subarray(4), bytes[3], bytes);
        }
    };
}

export class MysqlProxy {
    #server;
    #sockets = new Set();
    #fault;

    static async start(url) {
        const proxy = new MysqlProxy();
        const upstream = new URL(url);
        proxy.#server = createServer((client) => proxy.#accept(client, upstream));
        await new Promise((resolve, reject) => proxy.#server.once("error", reject).listen(0, "127.0.0.1", resolve));
        const through = new URL(url);
        through.hostname = "127.0.0.1";
        through.port = proxy.#server.address().port;
        proxy.url = through.href;
        return proxy;
    }

    // For the server that connects to this. Without it, newer clients insist on TLS, which could not be read here.
    env = { MARIADB_TLS_DISABLE_PEER_VERIFICATION: "1" };

    async stop() {
        this.#sockets.forEach((socket) => socket.destroy());
        await new Promise((resolve) => this.#server.close(resolve));
    }

    // As in pg-proxy.mjs, with the modes "cut" and "cut-after". `fault.at` is the statement that it happened at.
    interrupt(mode, sql, { skip = 0 } = {}) {
        return (this.#fault = { mode, pattern: sql, skip, fired: false });
    }

    clear() {
        this.#fault = undefined;
    }

    #matchingFault(sql) {
        const fault = this.#fault;
        if (!fault || fault.fired || !fault.pattern.test(sql) || fault.skip-- > 0) return undefined;
        Object.assign(fault, { fired: true, at: sql });
        return fault;
    }

    #accept(client, upstream) {
        const server = connect(Number(upstream.port || 3306), upstream.hostname);
        const cut = () => [client, server].forEach((socket) => socket.destroy());
        for (const socket of [client, server]) {
            socket.setNoDelay(true);
            this.#sockets.add(socket);
            socket.on("error", cut);
            socket.on("close", () => {
                this.#sockets.delete(socket);
                cut();
            });
        }

        const statements = new Map();
        let greeted = false;
        let authenticated = false;
        let preparing;
        let swallow;
        server.on("data", packetReader((payload, sequence, bytes) => {
            if (!greeted) {
                // This offers no TLS. The capabilities follow the version, the connection id, the
                // first part of the scramble and a filler.
                greeted = true;
                const capabilities = payload.indexOf(0, 1) + 1 + 4 + 8 + 1;
                payload.writeUInt16LE(payload.readUInt16LE(capabilities) & ~CLIENT_SSL, capabilities);
            } else if (!authenticated && payload[0] === 0) {
                authenticated = true;
            } else if (preparing !== undefined) {
                if (sequence === 1 && payload[0] === 0) statements.set(payload.readUInt32LE(1), preparing);
                preparing = undefined;
            }
            if (!swallow) return client.write(bytes);
            swallow.completed = payload[0] === 0;
            cut();
        }));
        client.on("data", packetReader((payload, sequence, bytes) => {
            if (authenticated && sequence === 0) {
                let sql;
                if (payload[0] === COM_QUERY) sql = payload.toString("utf8", 1);
                if (payload[0] === COM_STMT_PREPARE) preparing = payload.toString("utf8", 1);
                if (payload[0] === COM_STMT_EXECUTE) sql = statements.get(payload.readUInt32LE(1));
                const fault = sql !== undefined && this.#matchingFault(sql);
                if (fault?.mode === "cut") return cut();
                if (fault?.mode === "cut-after") swallow = fault;
            }
            server.write(bytes);
        }));
    }
}
