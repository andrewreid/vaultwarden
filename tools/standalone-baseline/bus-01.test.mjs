import { test } from "node:test";

import { sharedServer } from "./lib.mjs";
import { exercise, exercisePush, pushSkip } from "./bus-01-scenario.mjs";

const server = sharedServer();

test("BUS-01 wire and recipients", { timeout: 90_000 }, async (t) => {
    await exercise(t, await server());
});

test("BUS-01 push submissions and process origin", { skip: pushSkip, timeout: 110_000 },
    (t) => exercisePush(t, true));
