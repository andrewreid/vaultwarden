import { test } from "node:test";

import { exerciseCommitOrder, exerciseOverlappingGrants, refusal } from "./bus-04-scenario.mjs";
import { admin, sql } from "./database.mjs";
import { EXTERNAL_URL, Server } from "./lib.mjs";

const database = process.env.VW_BASELINE_DATABASE_URL && new URL(process.env.VW_BASELINE_DATABASE_URL);
const dialect = { "mysql:": "mysql", "postgresql:": "postgresql" }[database?.protocol] ?? "sqlite";

test("BUS-04 announces only what was committed", {
    skip: EXTERNAL_URL && "needs the database of the server", timeout: 90_000,
}, async (t) => {
    const origin = await Server.start({ ORG_EVENTS_ENABLED: "true" });
    t.after(() => origin.stop());
    // With binary logging, MySQL lets only an administrator create a trigger
    const run = (statement) => dialect === "mysql" ? admin(`USE ${database.pathname.slice(1)};\n${statement}`) : sql(origin, statement);
    await exerciseCommitOrder(t, {
        origin, listeners: [origin],
        async refuse(row) {
            const { create, drop } = refusal(dialect, row);
            await run(create);
            return () => run(drop);
        },
    });
});

test("BUS-04 tells a member with overlapping grants once", {
    skip: EXTERNAL_URL && "needs a server with groups enabled", timeout: 60_000,
}, async (t) => {
    const origin = await Server.start({ ORG_GROUPS_ENABLED: "true" });
    t.after(() => origin.stop());
    await exerciseOverlappingGrants(t, { origin, listeners: [origin] });
});
