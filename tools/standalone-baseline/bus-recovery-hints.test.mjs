import assert from "node:assert/strict";
import test from "node:test";
import { isVaultRecovery } from "./bus-recovery-hints.mjs";

const frame = (user = "account") => [1, {}, null, "ReceiveMessage", [{
    ContextId: null, Type: 17, Payload: { UserId: user, Date: "2027-01-02T00:00:00.000000Z" },
}]];

test("HA fixture admits only the existing refresh schema for its own account", () => {
    assert.equal(isVaultRecovery(frame(), "account"), true);
    assert.equal(isVaultRecovery(frame(), undefined), false);
    assert.throws(() => isVaultRecovery(frame("another account"), "account"));
    const extra = frame();
    extra[4][0].Payload.Id = "unexpected item";
    assert.throws(() => isVaultRecovery(extra, "account"));
    const malformed = frame();
    malformed[4][0].Payload.Date = "invalid";
    assert.throws(() => isVaultRecovery(malformed, "account"));
});

test("HA fixture keeps ordinary updates, actor frames, approvals and pings strict", () => {
    for (const type of [0, 1, 2, 5, 7, 10, 11, 15, 16]) {
        const ordinary = frame();
        ordinary[4][0].Type = type;
        assert.equal(isVaultRecovery(ordinary, "account"), false);
    }
    const actor = frame();
    actor[4][0].ContextId = "acting device";
    assert.equal(isVaultRecovery(actor, "account"), false);
    assert.equal(isVaultRecovery([6], "account"), false);
});
