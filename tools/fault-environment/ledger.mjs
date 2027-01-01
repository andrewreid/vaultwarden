// Only synthetic operation markers and outcomes belong in this file, never request/response bodies.
import { closeSync, fsyncSync, openSync, readFileSync, writeFileSync } from "node:fs";

const clock = () => ({ utc: new Date().toISOString(), elapsedMs: Math.round(performance.now()) });
const outcomes = new Set(["acknowledged", "rejected", "ambiguous-no-response"]);

export class Ledger {
    #next = 0;

    constructor(path) {
        this.path = path;
        closeSync(openSync(path, "wx", 0o600));
    }

    #append(entry) {
        const fd = openSync(this.path, "a");
        try {
            writeFileSync(fd, JSON.stringify({ ...entry, ...clock() }) + "\n");
            fsyncSync(fd);
        } finally {
            closeSync(fd);
        }
    }

    async attempt(replica, effect, send, witness = () => ({})) {
        const id = ++this.#next;
        this.#append({ event: "offered", id });
        this.#append({ event: "attempt", id, replica, effect });

        let answer;
        try {
            answer = await send();
        } catch (error) {
            if (!["AbortError", "TimeoutError"].includes(error.name) &&
                !(error instanceof TypeError && ["fetch failed", "terminated"].includes(error.message))) throw error;
            this.#append({ event: "response", id, outcome: "ambiguous-no-response" });
            return { id, outcome: "ambiguous-no-response" };
        }

        const outcome = answer.status >= 200 && answer.status < 300 ? "acknowledged" : "rejected";
        this.#append({
            event: "response", id, outcome, status: answer.status,
            ...(outcome === "acknowledged" && { witness: witness(answer.body) }),
        });
        return { ...answer, id, outcome };
    }

    seal() {
        this.#append({ event: "sealed", offered: this.#next });
    }
}

export class UnverifiedLedger extends Error {}
export class ReconciliationFailure extends Error {
    constructor(report) {
        super(`Reconciliation failed: ${JSON.stringify(report)}`);
        this.report = report;
    }
}

// A probe returns present, absent or partial. An unexpected API/DB error must throw, never imply absence.
export async function reconcile(path, probe) {
    const gap = (reason) => new UnverifiedLedger(`Unverified ledger: ${reason}`);
    const records = readFileSync(path, "utf8").split("\n");
    if (records.pop() !== "") throw gap("incomplete final record");
    let entries;
    try {
        entries = records.map((record) => JSON.parse(record));
    } catch {
        throw gap("invalid JSON record");
    }
    const seal = entries.pop();
    if (seal?.event !== "sealed") throw gap("missing final offered count");

    const offered = new Set();
    const attempts = new Map();
    const responses = new Map();
    for (const entry of entries) {
        const { id } = entry;
        if (!Number.isSafeInteger(id) || id < 1 || id > seal.offered) throw gap("unexpected operation ID");
        switch (entry.event) {
            case "offered":
                if (offered.has(id)) throw gap(`duplicate offer ${id}`);
                offered.add(id);
                break;
            case "attempt":
                if (!offered.has(id) || attempts.has(id)) throw gap(`unmatched attempt ${id}`);
                attempts.set(id, entry);
                break;
            case "response":
                if (!attempts.has(id) || responses.has(id) || !outcomes.has(entry.outcome)) {
                    throw gap(`unmatched response ${id}`);
                }
                responses.set(id, entry);
                break;
            default:
                throw gap("unknown record");
        }
    }

    if (seal.offered !== offered.size || offered.size !== attempts.size || attempts.size !== responses.size) {
        throw gap(`offered ${seal.offered}, offer records ${offered.size}, attempts ${attempts.size}, responses ${responses.size}`);
    }
    const results = [];
    for (const attempt of attempts.values()) {
        const response = responses.get(attempt.id);
        const state = await probe(attempt.effect, response.witness ?? {});
        if (!["present", "absent", "partial"].includes(state)) throw gap(`invalid probe result for ${attempt.id}`);
        const classification = state === "partial" ? "partial-effect"
            : response.outcome === "ambiguous-no-response" ? `ambiguous-${state}`
            : response.outcome === "acknowledged" ? (state === "present" ? "acknowledged-and-present" : "acknowledged-and-LOST")
            : (state === "present" ? "rejected-but-present" : "rejected-and-absent");
        results.push({ id: attempt.id, replica: attempt.replica, outcome: response.outcome, status: response.status, classification });
    }
    const report = { offered: seal.offered, recorded: attempts.size, results };
    if (results.some(({ classification }) => ["acknowledged-and-LOST", "partial-effect"].includes(classification))) {
        throw new ReconciliationFailure(report);
    }
    return report;
}
