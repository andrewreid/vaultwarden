// FIL-02: what a binary without the `s3` feature, such as that of the release images, does with an S3 folder.
// See docs/ha/FIL-02-shared-storage.md.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { EXTERNAL_URL, Recorder, Server, encrypted, signUp } from "./lib.mjs";

// This message is only compiled in without the feature
const MESSAGE = "S3 support is not enabled";
const withoutS3 = !EXTERNAL_URL && process.env.VW_BASELINE_BIN && readFileSync(process.env.VW_BASELINE_BIN).includes(MESSAGE);

test("FIL-02 a binary without S3 support starts with S3 folders, and fails at the first transfer", {
    skip: !withoutS3 && "needs a binary without the s3 feature",
}, async (t) => {
    const server = await Server.start({
        JOB_POLL_INTERVAL_MS: "0",
        ATTACHMENTS_FOLDER: "s3://fixture/attachments?region=us-west-2",
        SENDS_FOLDER: "s3://fixture/sends?region=us-west-2",
    });
    t.after(() => server.stop());
    const recorder = new Recorder(server);
    const owner = await signUp(recorder, "without-s3");
    const { id } = await owner.ok("POST", "/api/ciphers", {
        type: 2, name: encrypted("without S3"), favorite: false, secureNote: { type: 0 },
    });
    const fileName = encrypted("file name");
    const key = encrypted("file key");
    const attachment = await owner.ok("POST", `/api/ciphers/${id}/attachment/v2`, { key, fileName, fileSize: 4 });
    const send = await owner.ok("POST", "/api/sends/file/v2", {
        type: 1, authType: 2, key, name: encrypted("Send"), file: { fileName }, fileLength: 4,
        deletionDate: recorder.inOneWeek.toISOString(), disabled: false,
    });
    for (const { url } of [attachment, send]) assert.equal((await owner.upload(`/api${url}`, fileName, "file")).status, 400);
    assert.equal((await owner.call("GET", `/api/ciphers/${id}/attachment/${attachment.attachmentId}`)).status, 400);
    assert.ok(server.log.includes(MESSAGE), "the reason is in the log");
    // The reservations stay listed, without bytes
    assert.equal((await owner.ok("GET", `/api/ciphers/${id}`)).attachments.length, 1);
    assert.equal((await owner.ok("GET", "/api/sends")).data.length, 1);
});
