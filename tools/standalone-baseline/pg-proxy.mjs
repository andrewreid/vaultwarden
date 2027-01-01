// Sits between a vaultwarden process and PostgreSQL. It counts the round trips of a request, and interrupts one at a
// chosen statement. Neither the server nor the database knows about it, so there is nothing to add to either.
// See docs/ha/DB-01-consistency-boundaries.md.
//
// libpq, as Diesel uses it, waits for the answer to everything that it sends. So each `Query` or `Sync` message of the
// client ends exactly one round trip, and nothing else is under way on that connection.

import { connect, createServer } from "node:net";

const SSL_REQUEST = 80877103;
const GSS_REQUEST = 80877104;

// "SELECT users", "INSERT ciphers", "COMMIT": enough to follow what a request does, whatever the columns are
function summary(sql) {
    const [verb] = sql.trim().split(/[\s;]/, 1);
    const table = {
        SELECT: /\bFROM\s+\(*"?(\w+)/i,
        INSERT: /\bINTO\s+"?(\w+)/i,
        UPDATE: /^\s*UPDATE\s+"?(\w+)/i,
        DELETE: /\bFROM\s+"?(\w+)/i,
    }[verb.toUpperCase()]?.exec(sql)?.[1];
    return table ? `${verb.toUpperCase()} ${table}` : sql.trim().replace(/;$/, "");
}

const message = (type, body) => {
    const buffer = Buffer.alloc(5 + body.length);
    buffer.write(type, 0, "latin1");
    buffer.writeInt32BE(4 + body.length, 1);
    buffer.write(body, 5, "latin1");
    return buffer;
};
// Takes the place of a statement that has to fail. PostgreSQL raises the error itself, so that an open transaction is
// aborted as it is by any other failed statement.
const FAILING_QUERY = message("Q", "DO $$ BEGIN RAISE EXCEPTION 'interrupted by the test'; END $$\0");

export class PostgresProxy {
    #server;
    #upstream;
    #sockets = new Set();
    #trips;
    #fault;

    // `url` is the database, `proxy.url` is where it can be reached through this.
    static async start(url) {
        const proxy = new PostgresProxy();
        proxy.#upstream = new URL(url);
        proxy.#server = createServer((client) => proxy.#accept(client));
        await new Promise((resolve, reject) => proxy.#server.once("error", reject).listen(0, "127.0.0.1", resolve));
        const through = new URL(url);
        through.hostname = "127.0.0.1";
        through.port = proxy.#server.address().port;
        through.searchParams.set("sslmode", "disable");
        proxy.url = through.href;
        return proxy;
    }

    async stop() {
        this.#sockets.forEach((socket) => socket.destroy());
        await new Promise((resolve) => this.#server.close(resolve));
    }

    // Every round trip while `action` runs, as `{ kind, sql, summary }`. The kind is "prepare" when the statement is
    // only parsed, which happens the first time that a connection uses it, "execute" when it runs, and "ping" when the
    // pool checks the connection that it hands out.
    async record(action) {
        const trips = (this.#trips = []);
        try {
            await action();
        } finally {
            this.#trips = undefined;
        }
        return trips;
    }

    // Interrupts the next statement that matches `sql`, once `skip` of those have run:
    // - "cut": the connection is lost before the statement arrives. PostgreSQL rolls an open transaction back.
    // - "cut-after": PostgreSQL runs the statement, and the connection is lost before its answer arrives.
    // - "fail": PostgreSQL answers with an error, and the connection stays. With `always`, to all that match from then on.
    // - "hold": it waits until `release()` is called. `held` resolves once it does.
    // Returns the fault. `fault.fired` tells whether it happened. `clear()` takes it away, and releases it.
    interrupt(mode, sql, { skip = 0, always = false } = {}) {
        const fault = { mode, sql, skip, always, fired: false };
        fault.held = new Promise((resolve) => (fault.onHeld = resolve));
        fault.released = new Promise((resolve) => (fault.release = resolve));
        return (this.#fault = fault);
    }

    clear() {
        this.#fault?.release();
        this.#fault = undefined;
    }

    #matchingFault(trip) {
        const fault = this.#fault;
        if (!fault || trip.kind !== "execute" || !fault.sql.test(trip.sql)) return undefined;
        if (fault.fired && !fault.always) return undefined;
        if (fault.skip > 0) {
            fault.skip--;
            return undefined;
        }
        fault.fired = true;
        return fault;
    }

    #accept(client) {
        const server = connect(Number(this.#upstream.port || 5432), this.#upstream.hostname);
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

        // Set while the answer to a statement must not reach the client
        let swallow = false;
        server.on("data", (data) => (swallow ? cut() : client.write(data)));

        const statements = new Map();
        let started = false;
        let pending = Buffer.alloc(0);
        let trip = [];
        let sql = "";
        let parsed = false;

        const endTrip = async (kind) => {
            const buffer = Buffer.concat(trip);
            if (kind === "execute" && /^\s*SELECT 1\s*;?\s*$/.test(sql)) kind = "ping";
            const current = { kind, sql, summary: summary(sql) };
            trip = [];
            this.#trips?.push(current);
            const fault = this.#matchingFault(current);
            if (fault?.mode === "cut") return cut();
            if (fault?.mode === "cut-after") swallow = true;
            if (fault?.mode === "fail") return server.write(FAILING_QUERY);
            if (fault?.mode === "hold") {
                fault.onHeld();
                await fault.released;
            }
            server.write(buffer);
        };

        client.on("data", (data) => {
            pending = Buffer.concat([pending, data]);
            for (;;) {
                // The first messages have no type
                const header = started ? 1 : 0;
                if (pending.length < header + 4) return;
                const length = header + pending.readInt32BE(header);
                if (pending.length < length) return;
                const bytes = pending.subarray(0, length);
                pending = pending.subarray(length);
                if (!started) {
                    const code = bytes.readInt32BE(4);
                    if (code === SSL_REQUEST || code === GSS_REQUEST) {
                        client.write("N");
                    } else {
                        started = true;
                        server.write(bytes);
                    }
                    continue;
                }
                const type = String.fromCharCode(bytes[0]);
                const strings = () => bytes.subarray(5).toString("latin1").split("\0");
                // The password messages
                if (type === "p") {
                    server.write(bytes);
                    continue;
                }
                trip.push(bytes);
                if (type === "P") {
                    const [name, text] = strings();
                    statements.set(name, text);
                    sql = text;
                    parsed = true;
                } else if (type === "B") {
                    sql = statements.get(strings()[1]);
                    parsed = false;
                } else if (type === "Q") {
                    [sql] = strings();
                    endTrip("execute");
                } else if (type === "S") {
                    endTrip(parsed ? "prepare" : "execute");
                } else if (type === "X") {
                    server.end(Buffer.concat(trip));
                    return;
                }
            }
        });
    }
}
