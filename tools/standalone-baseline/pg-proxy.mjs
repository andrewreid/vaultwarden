// Sits between a vaultwarden process and PostgreSQL. It counts the round trips of a request, and interrupts one at a
// chosen statement. Neither the server nor the database knows about it, so there is nothing to add to either.
// See docs/ha/DB-01-consistency-boundaries.md.
//
// libpq, as Diesel uses it, waits for the answer to everything that it sends. So each `Query` or `Sync` message of the
// client ends exactly one round trip, and nothing else is under way on that connection.

import { connect, createServer } from "node:net";

import { until } from "./lib.mjs";

const SSL_REQUEST = 80877103;
const GSS_REQUEST = 80877104;
const CANCEL_REQUEST = 80877102;

// "SELECT users", "INSERT ciphers", "COMMIT": enough to follow what a request does, whatever the columns are
function summary(sql) {
    if (sql.startsWith("BEGIN; SET LOCAL")) return "BEGIN";
    if (sql.startsWith("WITH selected AS MATERIALIZED")) return "SELECT ciphers (personal lock or organization candidate)";
    if (sql.startsWith("WITH authority AS MATERIALIZED")) return "SELECT ciphers (membership fences then organization lock)";
    if (sql.startsWith("WITH locked AS (")) return "UPDATE users";
    if (sql.startsWith("WITH changed AS (")) {
        const data = sql.slice("WITH changed AS (".length, sql.lastIndexOf(" RETURNING 1)"));
        return `UPDATE users (with ${summary(data)})`;
    }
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
const FAILING_QUERY = message("Q", "DO $$ BEGIN RAISE EXCEPTION 'interrupted by the test' USING ERRCODE = '55P03'; END $$\0");

// Calls `handle(type, bytes)` for each whole message of a stream, all but the first messages of a client have this form
function messageReader(handle) {
    let pending = Buffer.alloc(0);
    return (data) => {
        pending = Buffer.concat([pending, data]);
        while (pending.length >= 5) {
            const length = 1 + pending.readInt32BE(1);
            if (pending.length < length) return;
            const bytes = pending.subarray(0, length);
            pending = pending.subarray(length);
            handle(String.fromCharCode(bytes[0]), bytes);
        }
    };
}

// The values of a row
function columnsOf(bytes) {
    const columns = [];
    for (let offset = 7; columns.length < bytes.readInt16BE(5); ) {
        const length = bytes.readInt32BE(offset);
        offset += 4;
        columns.push(length < 0 ? null : bytes.toString("utf8", offset, offset + length));
        offset += Math.max(length, 0);
    }
    return columns;
}

const textOf = (bytes) => bytes.subarray(5).toString("utf8").split("\0");

export class PostgresProxy {
    #server;
    #upstream;
    #sockets = new Set();
    #connections = new Set();
    #trips;
    #recordsConnections = false;
    #recordsParameters = false;
    #started = 0;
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

    // The rows that `sql` returns, as arrays of strings. It runs on a connection of the server while that is idle, so
    // there is no need to log in. Only for when no request is under way.
    async query(sql) {
        const isIdle = ({ idle, query }) => idle && !query;
        const connection = await until("a connection of the server is idle", () => [...this.#connections].find(isIdle));
        const timer = setTimeout(() => connection.server.destroy(), 15_000);
        return new Promise((resolve, reject) => {
            connection.query = { rows: [], resolve, reject };
            connection.server.write(message("Q", `${sql}\0`));
        }).finally(() => clearTimeout(timer));
    }

    // Every round trip while `action` runs, as `{ kind, sql, summary, result }`. The kind is "prepare" when the
    // statement is only parsed, which happens the first time that a connection uses it, "execute" when it runs, and
    // "ping" when the pool checks the connection that it hands out. The result is what PostgreSQL says it did, such as
    // "UPDATE 1". With `connections` there is also an entry of the kind "connect" and "disconnect" for each connection,
    // and all have the number of their `connection`, counted in the order that they start.
    // action receives the live array so a caller can wait for durable completion before releasing a fault.
    async record(action, { connections = false, parameters = false } = {}) {
        const trips = (this.#trips = []);
        this.#recordsConnections = connections;
        this.#recordsParameters = parameters;
        try {
            await action(trips);
        } finally {
            this.#trips = undefined;
            this.#recordsParameters = false;
        }
        return trips;
    }

    // Interrupts the next statement that matches `sql`, once `skip` of those have run:
    // - "cut": the connection is lost before the statement arrives. PostgreSQL rolls an open transaction back.
    // - "cut-after": PostgreSQL runs the statement, and the connection is lost before its answer arrives. `completed` is
    //   then what PostgreSQL said that it did.
    // - "fail": PostgreSQL answers with an error, and the connection stays. With `always`, to all that match from then on.
    // - "hold": it waits until `release()` is called. `held` resolves once it waits.
    // - "hold-after": PostgreSQL completes the statement, but its answer waits for `release()`; `held` and
    //   `completed` establish that the effect is durable before the client can continue.
    // - "hold-both": independently holds before forwarding and after durable completion.
    // Returns the fault. `fault.fired` tells whether it happened, `fault.at` at which statement. `clear()` takes it away, and releases it.
    interrupt(mode, sql, { skip = 0, always = false } = {}) {
        const fault = { mode, sql, skip, always, fired: false };
        fault.held = new Promise((resolve) => (fault.onHeld = resolve));
        fault.released = new Promise((resolve) => (fault.release = resolve));
        fault.afterHeld = new Promise((resolve) => (fault.onAfterHeld = resolve));
        fault.responseReleased = new Promise((resolve) => (fault.releaseResponse = resolve));
        return (this.#fault = fault);
    }

    clear() {
        this.#fault?.release();
        this.#fault?.releaseResponse();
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
        fault.at = trip.sql;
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
                this.#connections.delete(connection);
                connection.query?.reject(new Error("The connection was lost before the query was answered"));
                cut();
            });
        }

        const connection = { server, idle: false };
        this.#connections.add(connection);
        // Given when it starts, as connections that are opened at the same time can start in another order
        let number;
        const recordConnection = (kind) => this.#recordsConnections && this.#trips?.push({ kind, connection: number });
        // The statement that is under way, and the fault whose answer must not reach the client
        let current;
        let swallow;
        let heldResponses = [];
        server.on("data", messageReader((type, bytes) => {
            if (type === "E" && current) current.sqlState = textOf(bytes).find((field) => field.startsWith("C"))?.slice(1);
            if (type === "Z" && current) current.elapsedMs=performance.now()-current.startedAt;
            const { query } = connection;
            if (query) {
                if (type === "D") query.rows.push(columnsOf(bytes));
                if (type === "E") query.error = new Error(textOf(bytes).join(" "));
                if (type !== "Z") return;
                connection.query = undefined;
                return query.error ? query.reject(query.error) : query.resolve(query.rows);
            }
            if (type === "C" && current) [current.result] = textOf(bytes);
            // It is done, and ready for the next
            if (type === "Z") connection.idle = String.fromCharCode(bytes[5]) === "I";
            if (!swallow) return client.write(bytes);
            if (["hold-after", "hold-both"].includes(swallow.mode)) {
                heldResponses.push(bytes);
                if (type === "Z") {
                    const fault = swallow;
                    fault.completed = current.result;
                    (fault.mode === "hold-both" ? fault.onAfterHeld : fault.onHeld)();
                    void (fault.mode === "hold-both" ? fault.responseReleased : fault.released).then(() => {
                        swallow = undefined;
                        if (!client.destroyed) heldResponses.forEach((response) => client.write(response));
                        heldResponses = [];
                    });
                }
                return;
            }
            if (type === "Z") {
                swallow.completed = current.result;
                cut();
            }
        }));

        const statements = new Map();
        let started = false;
        let pending = Buffer.alloc(0);
        let trip = [];
        let sql = "";
        let parsed = false;
        let parameters = [];

        const endTrip = async (kind) => {
            const buffer = Buffer.concat(trip);
            if (kind === "execute" && /^\s*SELECT 1\s*;?\s*$/.test(sql)) kind = "ping";
            current = { kind, sql, summary: summary(sql), connection: number,startedAt:performance.now(),
                ...(this.#recordsParameters && { parameters }) };
            parameters = [];
            connection.idle = false;
            trip = [];
            this.#trips?.push(current);
            const fault = this.#matchingFault(current);
            if (fault?.mode === "cut") return cut();
            if (["cut-after", "hold-after", "hold-both"].includes(fault?.mode)) swallow = fault;
            if (fault?.mode === "fail") return server.write(FAILING_QUERY);
            if (["hold", "hold-both"].includes(fault?.mode)) {
                fault.onHeld();
                await fault.released;
            }
            server.write(buffer);
        };

        const readMessages = messageReader((type, bytes) => {
            // The password messages
            if (type === "p") return server.write(bytes);
            trip.push(bytes);
            if (type === "P") {
                const [name, text] = textOf(bytes);
                statements.set(name, text);
                sql = text;
                parsed = true;
            } else if (type === "B") {
                sql = statements.get(textOf(bytes)[1]);
                if (this.#recordsParameters) {
                    let offset = bytes.indexOf(0, bytes.indexOf(0, 5) + 1) + 1;
                    const formats = bytes.readUInt16BE(offset);
                    offset += 2 + 2 * formats;
                    const count = bytes.readUInt16BE(offset);
                    offset += 2;
                    parameters = [];
                    for (let i = 0; i < count; i++) {
                        const length = bytes.readInt32BE(offset);
                        offset += 4;
                        parameters.push(length < 0 ? null : bytes.toString("utf8", offset, offset + length));
                        offset += Math.max(length, 0);
                    }
                }
                parsed = false;
            } else if (type === "Q") {
                [sql] = textOf(bytes);
                endTrip("execute");
            } else if (type === "S") {
                endTrip(parsed ? "prepare" : "execute");
            } else if (type === "X") {
                recordConnection("disconnect");
                server.end(Buffer.concat(trip));
            }
        });
        // The first messages have no type
        client.on("data", (data) => {
            if (started) return readMessages(data);
            pending = Buffer.concat([pending, data]);
            while (!started && pending.length >= 8 && pending.length >= pending.readInt32BE(0)) {
                const bytes = pending.subarray(0, pending.readInt32BE(0));
                pending = pending.subarray(bytes.length);
                const code = bytes.readInt32BE(4);
                if ([SSL_REQUEST, GSS_REQUEST].includes(code)) {
                    client.write("N");
                } else {
                    started = true;
                    // A cancel request has nothing after it, and isn't a session
                    if (code !== CANCEL_REQUEST) {
                        number = ++this.#started;
                        recordConnection("connect");
                    }
                    server.write(bytes);
                    readMessages(pending);
                }
            }
        });
    }
}
