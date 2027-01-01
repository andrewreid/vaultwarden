// Only synthetic operation markers and outcomes belong in this file, never request/response bodies.
import { closeSync, fsyncSync, openSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";

const clock = () => ({ utc: new Date().toISOString(), elapsedMs: Math.round(performance.now()) });
const outcomes = new Set(["acknowledged", "rejected", "ambiguous-no-response"]);

export class Ledger {
    #next = 0;
    #inFlight = new Set();

    constructor(path) {
        this.path = path;
        closeSync(openSync(path, "wx", 0o600));
        const directory = openSync(dirname(path), "r");
        try {
            fsyncSync(directory);
        } finally {
            closeSync(directory);
        }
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
        if (effect.object && this.#inFlight.has(effect.object)) {
            throw new UnverifiedLedger("overlapping operations on the same object");
        }
        this.#inFlight.add(effect.object);
        try {
            return await this.#attempt(replica, effect, send, witness);
        } finally {
            this.#inFlight.delete(effect.object);
        }
    }

    async #attempt(replica, effect, send, witness) {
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

        const outcome = [502, 503, 504].includes(answer.status) ? "ambiguous-no-response"
            : answer.status >= 200 && answer.status < 300 ? "acknowledged" : "rejected";
        this.#append({
            event: "response", id, outcome, status: answer.status,
            ...(outcome === "acknowledged" && { witness: await witness(answer.body) }),
        });
        return { ...answer, id, outcome };
    }

    seal(offered) {
        this.#append({ event: "sealed", offered });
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

    if (!seal.offered || seal.offered !== offered.size || offered.size !== attempts.size || attempts.size !== responses.size) {
        throw gap(`offered ${seal.offered}, offer records ${offered.size}, attempts ${attempts.size}, responses ${responses.size}`);
    }
    const histories = new Map();
    for (const attempt of attempts.values()) {
        const response = responses.get(attempt.id);
        const object = attempt.effect.object ?? attempt.id;
        if (!histories.has(object)) histories.set(object, []);
        histories.get(object).push({ ...attempt, ...response });
    }
    const results = [];
    for (const history of histories.values()) results.push(...await compareHistory(history, probe));
    results.sort((a, b) => a.id - b.id);
    const report = { offered: seal.offered, recorded: attempts.size, results };
    if (results.some(({ classification, expectedRejection }) =>
        ["acknowledged-and-LOST", "partial-effect"].includes(classification) ||
        (classification === "rejected-but-present" && !expectedRejection))) {
        throw new ReconciliationFailure(report);
    }
    return report;
}

// Work on a single object is issued serially. A later durable acknowledgement supersedes earlier
// operations; an ambiguous operation can supersede it only with a matching recovered witness.
async function compareHistory(history, probe) {
    const anchor = history.findLastIndex(({ outcome }) => outcome === "acknowledged");
    const observed = new Map();
    for (const entry of history.slice(Math.max(0, anchor))) {
        const state = await probe(entry.effect, entry.witness ?? {});
        if (!["present", "absent", "partial"].includes(state)) {
            throw new UnverifiedLedger(`Unverified ledger: invalid probe result for ${entry.id}`);
        }
        observed.set(entry, state);
    }
    const matches = (entry) => observed.get(entry) === (entry.effect.deleted ? "absent" : "present");
    const current = anchor !== -1 && matches(history[anchor]) ? anchor : history.findLastIndex((entry) =>
        entry.outcome === "ambiguous-no-response" && matches(entry));
    return history.map((entry, index) => {
        const { id, replica, outcome, status, effect } = entry;
        const state = observed.get(entry);
        let classification;
        if (index < anchor || (index < current && index === anchor)) {
            classification = `${outcome === "ambiguous-no-response" ? "ambiguous" : outcome}-superseded`;
        } else if (outcome === "acknowledged") {
            if (matches(entry)) classification = effect.deleted ? "acknowledged-delete-absent" : "acknowledged-and-present";
            else classification = state === "partial" && !effect.deleted ? "partial-effect" : "acknowledged-and-LOST";
        } else if (current !== -1 && index !== current && !matches(entry)) {
            classification = outcome === "rejected" ? "rejected-and-absent" : "ambiguous-absent";
        } else if (state === "partial") {
            classification = "partial-effect";
        } else if (outcome === "ambiguous-no-response") {
            classification = matches(entry) ? "ambiguous-present" : "ambiguous-absent";
        } else {
            classification = matches(entry) ? "rejected-but-present" : "rejected-and-absent";
        }
        return { id, replica, outcome, status, classification,
            ...(effect.expectedRejection && { expectedRejection: true }) };
    });
}
