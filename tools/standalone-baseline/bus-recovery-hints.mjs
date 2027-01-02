// Only HA notification fixtures opt in. Ordinary frames and all standalone snapshots stay strict.
import assert from "node:assert/strict";

export function isVaultRecovery(message, user) {
    const update = message[4]?.[0];
    if (!isVaultRecoveryUpdate(update, user)) return false;
    assert.equal(message.length, 5);
    assert.deepEqual(message.slice(0, 4), [1, {}, null, "ReceiveMessage"]);
    assert.equal(message[4].length, 1);
    return true;
}

export function isVaultRecoveryUpdate(update, user) {
    if (!user || update?.Type !== 17 || update.ContextId !== null) return false;
    assert.deepEqual(Object.keys(update).sort(), ["ContextId", "Payload", "Type"]);
    assert.deepEqual(Object.keys(update.Payload).sort(), ["Date", "UserId"]);
    assert.equal(update.Payload.UserId, user, "recovery must target this socket's account");
    assert.equal(typeof update.Payload.Date, "string");
    assert.ok(Number.isFinite(Date.parse(update.Payload.Date)), "recovery needs a valid revision date");
    return true;
}
