import assert from "node:assert/strict";
import { rmSync } from "node:fs";
import { test } from "node:test";
import { Recorder, encrypted, signUp, until } from "../standalone-baseline/lib.mjs";
import { login, sendData } from "../standalone-baseline/through-proxy.mjs";
import { Lab } from "./lab.mjs";

// Real process interruption after the cipher and folder writes, before the favorite finishes.
// The ledger is persisted before sending, and B independently reconciles A's ambiguous attempt.
test("DB-06 two replicas keep compound rows coherent after a killed writer", async (t) => {
    const lab = new Lab({ JOB_POLL_INTERVAL_MS: "0" });
    let success = false;
    t.after(async () => {
        await lab.close();
        if (success && !lab.keepEvidence) rmSync(lab.evidence, { recursive: true, force: true });
        else t.diagnostic(`Fault evidence: ${lab.evidence}`);
    });
    await lab.start();
    const recorder = new Recorder(lab.server("A"));
    const owner = await signUp(recorder, "db06-two-replica");
    const ledgers = { A: lab.ledger("replica-a"), B: lab.ledger("replica-b") };
    const operation = (replica, kind) => ({ ledger: ledgers[replica], effect: { kind } });
    const call = (replica, method, path, json) => lab.call(replica, method, path, { token: owner.token, json }, operation(replica, "compound-mutation"));
    const initial = await owner.ok("POST", "/api/ciphers", login("initial"));
    const folder = await owner.ok("POST", "/api/folders", { name: encrypted("folder") });
    const ledger = lab.ledger("compound-interruption");
    await lab.db.sql(`CREATE FUNCTION db06_hold() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.cipher_uuid = '${initial.id}' THEN PERFORM pg_sleep(30); END IF; RETURN NEW; END $$;
        CREATE TRIGGER db06_hold BEFORE INSERT ON favorites FOR EACH ROW EXECUTE FUNCTION db06_hold()`);
    const pending = lab.call("A", "PUT", `/api/ciphers/${initial.id}`, {
        token: owner.token, json: login("interrupted", { folderId: folder.id, favorite: true, lastKnownRevisionDate: initial.revisionDate }),
    }, { ledger, effect: { kind: "cipher-edit", object: initial.id } });
    let pid;
    await until("the edit has reached its favorite statement", async () => {
        const found = await lab.db.sql("SELECT pid FROM pg_stat_activity WHERE application_name = 'vw-A' AND wait_event = 'PgSleep'");
        if (found) pid = Number(found);
        return Boolean(pid);
    }, 5_000);
    await lab.replicaFault("A", "kill");
    await lab.db.sql(`SELECT pg_terminate_backend(${pid})`);
    const failed = await pending;
    assert.equal(failed.outcome, "ambiguous-no-response");
    lab.seal(ledger);
    const after = await call("B", "GET", `/api/ciphers/${initial.id}`);
    assert.equal(after.status, 200);
    assert.deepEqual(after.body, initial);
    await lab.db.sql("DROP TRIGGER db06_hold ON favorites; DROP FUNCTION db06_hold()");
    await lab.replicaFault("A", "restart");
    const edits = await Promise.all(["A", "B"].map((replica) => call(replica, "PUT", `/api/ciphers/${initial.id}`,
        login(`edit ${replica}`, { lastKnownRevisionDate: initial.revisionDate }))));
    assert.deepEqual(edits.map((r) => r.status).sort(), [200, 400]);
    const winner = edits.findIndex((r) => r.status === 200);
    assert.equal((await call("B", "GET", `/api/ciphers/${initial.id}`)).body.name, encrypted(`edit ${["A", "B"][winner]}`));
    const send = (await call("A", "POST", "/api/sends", sendData(recorder, { maxAccessCount: 1 }))).body;
    const token = await lab.call("B", "POST", "/identity/connect/token", {
        form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: send.accessId },
    }, operation("B", "send-token"));
    assert.equal(token.status, 200);
    const accesses = await Promise.all(["A", "B"].map((replica) => lab.call(replica, "POST", "/api/sends/access", {
        token: token.body.access_token,
    }, operation(replica, "send-access"))));
    assert.deepEqual(accesses.map((r) => r.status).sort(), [200, 404]);
    assert.equal((await call("B", "GET", `/api/sends/${send.id}`)).body.accessCount, 1);
    lab.seal(ledgers.A);
    lab.seal(ledgers.B);
    success = true;
});
