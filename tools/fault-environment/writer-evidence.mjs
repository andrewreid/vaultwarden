// Collate completed DB-07 runs. The archive preserves the original off-system ledgers and timelines, without server logs.
// Usage: node tools/fault-environment/writer-evidence.mjs <evidence-directory> <output-directory>
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";

const [input, output] = process.argv.slice(2, 4).map((path) => resolve(path));
const recheck = process.argv[4] === "--recheck";
assert.ok(input && output, "supply an evidence directory and an output directory");
const root = resolve(import.meta.dirname, "../..");
const scenarios = ["planned", "forced-demotion", "crash", "unfenced-split-brain"];
const files = ["src/db/mod.rs", "src/db/writer.rs", "src/db/writer/tests.rs", "tools/fault-environment/lab.mjs",
    "tools/fault-environment/writer-changes.test.mjs", "tools/fault-environment/writer-pair.mjs", "tools/standalone-baseline/container-runtime.mjs"];
const counts = (values) => values.reduce((result, value) => ({ ...result, [value]: (result[value] ?? 0) + 1 }), {});
const raw = [];
const results = [];
for (const directory of readdirSync(input, { withFileTypes: true }).filter((entry) => entry.isDirectory()).map(({ name }) => name)) {
    const entries = {};
    for (const file of readdirSync(join(input, directory)).filter((name) => name.endsWith(".ndjson"))) {
        const text = readFileSync(join(input, directory, file), "utf8");
        assert.ok(text.endsWith("\n"), `${directory}/${file}: truncated evidence`);
        entries[file] = text.trimEnd().split("\n").map((line) => JSON.parse(line));
    }
    const timeline = entries["timeline.ndjson"];
    const scope = timeline.find(({ event }) => event === "db07-scope");
    assert.ok(scope && scenarios.includes(scope.scenario), `${directory}: missing scope`);
    const event = (name) => {
        const found = timeline.find(({ event }) => event === name);
        assert.ok(found, `${directory}: missing ${name}`);
        return found;
    };
    const unsafe = scope.scenario === "unfenced-split-brain";
    const comparison = event(unsafe ? "unsafe-new-history" : "reconciled-writes");
    const outcomes = counts(comparison.results.map(({ classification }) => classification));
    if (unsafe) {
        assert.ok(event("fencing-precondition-violated").finding);
        assert.equal(event("returning-stale-writer-accepted").status, 200);
        assert.equal(outcomes["acknowledged-and-LOST"], 2);
        event("unsafe-old-history");
        event("isolated-new-revocation");
    } else {
        assert.equal(outcomes["acknowledged-and-LOST"] ?? 0, 0);
        assert.equal(outcomes["partial-effect"] ?? 0, 0);
        assert.ok(event("writer-withdrawn").durationMs < 10_000);
        assert.ok(event("first-write-after-promotion").fromFaultMs < 60_000);
        assert.equal(event("api-restore-window").successes, 30);
        event("reconciled-enrollment");
        event("reconciled-returned-standby");
    }
    for (const [name, rows] of Object.entries(entries).filter(([name]) => name !== "timeline.ndjson")) {
        const seal = rows.at(-1);
        assert.equal(seal.event, "sealed", `${directory}/${name}`);
        for (const type of ["offered", "attempt", "response"]) assert.equal(rows.filter(({ event }) => event === type).length, seal.offered);
    }
    raw.push({ directory, entries });
    results.push({ scenario: scope.scenario, repetition: scope.repetition, directory, build: scope.build, outcomes,
        observations: timeline.filter(({ event }) => ["bounded-validation-wait", "idle-sessions-retired", "held-read-without-fence",
            "writer-session-contract", "old-writer-fenced", "held-authorization-fenced", "writer-withdrawn", "first-write-after-promotion",
            "old-standby-refused", "api-restore-window", "fencing-precondition-violated", "returning-stale-writer-accepted"].includes(event)) });
}
for (const scenario of scenarios) {
    assert.deepEqual(results.filter((result) => result.scenario === scenario).map(({ repetition }) => repetition).sort(), recheck ? [1] : [1, 2, 3, 4, 5],
        `${scenario}: require complete, unique repetitions for this evidence scope`);
}
mkdirSync(output, { recursive: true });
writeFileSync(join(output, "raw-ledgers-and-timelines.json.gz"), gzipSync(JSON.stringify(raw)));
writeFileSync(join(output, "results.json"), JSON.stringify({
    targetStatus: "FND-02 PROPOSED; diagnostic workload, no HA release claim",
    evidenceScope: recheck ? "affected-drill recheck after pool-only retirement change; one repetition per fault" : "five repetitions per fault",
    harnessRevision: execFileSync("git", ["log", "-1", "--format=%H", "--", ...files], { cwd: root, encoding: "utf8" }).trim(),
    sourceSha256: Object.fromEntries(files.map((file) => [file, createHash("sha256").update(readFileSync(join(root, file))).digest("hex")])),
    results: results.sort((a, b) => a.repetition - b.repetition || scenarios.indexOf(a.scenario) - scenarios.indexOf(b.scenario)),
}, null, 2) + "\n");
console.log(`Preserved ${results.length} runs; unsafe split-brain observations remain findings.`);
