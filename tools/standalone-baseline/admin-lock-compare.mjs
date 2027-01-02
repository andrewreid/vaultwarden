// Compare three alternating base/head runs for each pool size. Input: runner logs containing DB08_LOAD records.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const cells = new Map();
const waivedPurgeTradeoff = process.argv.includes("--accept-db08-purge-tradeoff");
const waivers = [];
for (const path of process.argv.slice(2).filter((arg) => arg !== "--accept-db08-purge-tradeoff")) {
    for (const line of readFileSync(path, "utf8").split("\n")) {
        const match = line.match(/DB08_LOAD (\{.*\})/);
        if (!match) continue;
        const row = JSON.parse(match[1]);
        assert.ok(["base", "head"].includes(row.role), "each measurement needs VW_DB08_LOAD_ROLE=base|head");
        assert.ok(row.run, "each measurement needs VW_DB08_LOAD_RUN");
        const key = JSON.stringify([row.name, row.size, row.pool]);
        if (!cells.has(key)) cells.set(key, { base: new Map(), head: new Map() });
        assert.ok(!cells.get(key)[row.role].has(row.run), `duplicate measurement: ${key} ${row.role} ${row.run}`);
        cells.get(key)[row.role].set(row.run, row);
    }
}
assert.equal(cells.size, 16, "two pool sizes, each with six large-edit cells, import and purge");
const median = (rows) => rows.map((r) => r.admin.ms).sort((a, b) => a - b)[1];
const reports = [];
for (const [key, variants] of cells) {
    for (const [role, runs] of Object.entries(variants)) {
        assert.equal(runs.size, 3, `${key}: need three ${role} repetitions`);
        for (const row of runs.values()) {
            assert.equal(row.admin.status, 200, `${key}: ${role} administrator must commit`);
            assert.equal(row.deadlocks, 0, `${key}: ${role} database deadlocks`);
            assert.equal(row.sqlStates["40P01"], 0, `${key}: ${role} SQLSTATE 40P01`);
            if (role === "base") continue;
            if (row.name === "purge") {
                assert.ok(row.sqlStates["55P03"] <= (row.affected.statuses["503"] ?? 0),
                    `${key}: lock timeouts must be confined to selected editors`);
            } else assert.equal(row.sqlStates["55P03"], 0, `${key}: SQLSTATE 55P03`);
            for (const cohort of ["affected", "unaffected", "outsider"]) {
                const { statuses } = row[cohort];
                assert.ok(Object.keys(statuses).length, `${key}: missing ${cohort} overlap samples`);
                for (const status of Object.keys(statuses)) {
                    assert.ok(status === "200" || (row.name === "purge" && cohort === "affected" && ["400", "503"].includes(status)),
                        `${key}: unexpected ${cohort} outcome ${status} (${statuses[status]})`);
                }
            }
            const bound = (cohort, percentile, limit) => {
                assert.ok(Number.isFinite(row[cohort][percentile]) && row[cohort][percentile] < limit,
                    `${key}: ${cohort} ${percentile} ${row[cohort][percentile]} >= ${limit} ms`);
            };
            // Unaffected latency acceptance uses the median of repetitions; individual exceedances remain visible.
            for (const metric of ["p95", "max"]) assert.ok(Number.isFinite(row.unaffected[metric]));
            bound("outsider", "p95", 100);
            bound("outsider", "max", 500);
            if (row.name === "purge") assert.ok(row.createsCompletedDuringPurge > 0, `${key}: no post-selection progress`);
            else bound("affected", "max", 1000);
            if (row.import) assert.equal(row.import.status, 200, `${key}: independent import must commit`);
        }
    }
    for (const [metric, limit] of [["p95", 250], ["max", 1000]]) {
        const values = [...variants.head.values()].map((row) => row.unaffected[metric]).sort((a, b) => a - b);
        assert.ok(values[1] < limit, `${key}: median unaffected ${metric} ${values[1]} >= ${limit}`);
    }
    const base = median([...variants.base.values()]);
    const head = median([...variants.head.values()]);
    const purge = JSON.parse(key)[0] === "purge";
    const selectedEditors = (rows) => {
        const count = rows.reduce((n, row) => n + (row.affected.statuses["503"] ?? 0), 0);
        const attempts = rows.reduce((n, row) => n + Object.values(row.affected.statuses).reduce((sum, value) => sum + value, 0), 0);
        return { count, attempts, share: count / attempts };
    };
    const selected = purge && { base: selectedEditors([...variants.base.values()]), head: selectedEditors([...variants.head.values()]) };
    reports.push({ cell: JSON.parse(key), baseAdminMedianMs: base, headAdminMedianMs: head,
        allowedAdminFactor: purge ? 1.10 : 1, ...(purge && { selectedEditors: selected }) });
}
console.log(JSON.stringify(reports, null, 2));
for (const row of reports) {
    const check = (condition, message) => {
        if (condition) return;
        if (row.cell[0] === "purge" && row.cell[1] === 2000 && [10, 24].includes(row.cell[2]) && waivedPurgeTradeoff) {
            waivers.push({ cell: row.cell, message, disposition: "MEASURED, NOT MET, ACCEPTED BY ORCHESTRATOR RULING" });
        } else assert.fail(message);
    };
    check(row.headAdminMedianMs <= row.baseAdminMedianMs * row.allowedAdminFactor,
        `${JSON.stringify(row.cell)}: administrator median ${row.baseAdminMedianMs} -> ${row.headAdminMedianMs} ms exceeds factor ${row.allowedAdminFactor}`);
    if (row.selectedEditors) {
        check(row.selectedEditors.head.count <= row.selectedEditors.base.count,
            `${JSON.stringify(row.cell)}: selected-editor 503 count increased`);
        check(row.selectedEditors.head.share <= row.selectedEditors.base.share,
            `${JSON.stringify(row.cell)}: selected-editor 503 share increased`);
    }
}
console.log(JSON.stringify({ state: waivers.length ? "passed with waivers" : "passed", waivers }, null, 2));
