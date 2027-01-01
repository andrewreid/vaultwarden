import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { Ledger, ReconciliationFailure, UnverifiedLedger, reconcile } from "./ledger.mjs";

function ledgerFixture(t) {
    const dir = mkdtempSync(join(tmpdir(), "vw-fault-ledger-test-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return new Ledger(join(dir, "ledger.ndjson"));
}

const reply = (status) => () => ({ status });
const probe = (state) => (effect) => state == null ? "absent"
    : effect.deleted || state === effect.value ? "present" : "partial";
const classes = (report) => report.results.map(({ classification }) => classification);

test("gateway ambiguity can supersede an acknowledgement only if its content survived", async (t) => {
    for (const gateway of [502, 503, 504]) {
        const ledger = ledgerFixture(t);
        await ledger.attempt("A", { object: "item", value: "original" }, reply(200));
        await ledger.attempt("B", { object: "item", value: "updated" }, reply(gateway));
        ledger.seal(2);
        assert.deepEqual(classes(await reconcile(ledger.path, probe("original"))), ["acknowledged-and-present", "ambiguous-absent"]);
        assert.deepEqual(classes(await reconcile(ledger.path, probe("updated"))), ["acknowledged-superseded", "ambiguous-present"]);
        await assert.rejects(() => reconcile(ledger.path, probe("corrupt")), ReconciliationFailure);
    }
});

test("connection resets are ambiguous and a later ambiguous delete may account for absence", async (t) => {
    const ledger = ledgerFixture(t);
    await ledger.attempt("A", { object: "item", value: "original" }, reply(200));
    const result = await ledger.attempt("B", { object: "item", deleted: true }, () => {
        throw new TypeError("fetch failed", { cause: Object.assign(new Error("connection reset"), { code: "ECONNRESET" }) });
    });
    assert.equal(result.outcome, "ambiguous-no-response");
    ledger.seal(2);
    assert.deepEqual(classes(await reconcile(ledger.path, probe(null))), ["acknowledged-superseded", "ambiguous-present"]);
    assert.deepEqual(classes(await reconcile(ledger.path, probe("original"))), ["acknowledged-and-present", "ambiguous-absent"]);
});

test("a rejected write that took effect fails unless explicitly expected", async (t) => {
    for (const expectedRejection of [false, true]) {
        const ledger = ledgerFixture(t);
        await ledger.attempt("A", { value: "inserted", expectedRejection }, reply(500));
        ledger.seal(1);
        const read = () => reconcile(ledger.path, probe("inserted"));
        if (expectedRejection) assert.deepEqual(classes(await read()), ["rejected-but-present"]);
        else await assert.rejects(read, (e) => e instanceof ReconciliationFailure && classes(e.report)[0] === "rejected-but-present");
    }
});

test("an independent offered count detects a missing dispatch record", async (t) => {
    const ledger = ledgerFixture(t);
    await ledger.attempt("A", { value: "one" }, reply(200));
    ledger.seal(2);
    await assert.rejects(() => reconcile(ledger.path, probe("one")), UnverifiedLedger);
});
