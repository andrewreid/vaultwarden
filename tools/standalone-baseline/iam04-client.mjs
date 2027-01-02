import assert from "node:assert/strict";

export function expectUnavailable({ status, headers, body }, operation) {
    assert.equal(status, 503, operation);
    assert.equal(headers["content-type"], "application/json", operation);
    assert.equal(headers["cache-control"], "no-cache, no-store, max-age=0", operation);
    assert.equal(headers["retry-after"], "5", operation);
    assert.deepEqual(body, { error: "temporarily_unavailable" }, operation);
}

// Source-verified terminal branches in IAM-01 and NET-01. On the shared JavaScript
// sync path the caller supplies the final response after any 401 replay.
export function applyClientResponse(cohort, state, operation, { status, body }) {
    const rejected = operation === "refresh"
        ? (status === 400 && body?.error === "invalid_grant") || (cohort !== "javascript" && [401, 403].includes(status))
        : cohort === "javascript" && [401, 403].includes(status);
    if (rejected) {
        state.access = state.refresh = undefined;
        // IAM-01 verifies cache erasure for shared JavaScript and Android.
        if (cohort !== "ios") state.cache = undefined;
    } else if (status === 200) {
        if (operation === "refresh") {
            state.access = body.access_token;
            state.refresh = body.refresh_token;
        } else {
            state.cache = body.ciphers;
        }
    }
}
