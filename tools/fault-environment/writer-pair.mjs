// Two real PostgreSQL postmasters in one disposable, resource-bounded container. No failover manager or election.
// Shared failure domain: this qualifies pool behavior, not the LAB-01 deployment or disk-loss durability.
import assert from "node:assert/strict";
import { readSettings } from "../standalone-baseline/database-service.mjs";
import { until } from "../standalone-baseline/lib.mjs";

const { POSTGRES_USER } = readSettings();
const primary = "$PGDATA";
const standby = "/tmp/db07-standby";

export class WriterPair {
    constructor(db) { this.db = db; }

    root(script) { return this.db.runtime.exec([], ["sh", "-ec", script], 30_000); }
    postgres(script) { return this.db.runtime.exec([], ["su", "postgres", "-c", script], 30_000); }
    sql(port, query) { return this.db.sql(query, { port }); }

    async seed() {
        await this.root(`printf '\nhost replication all 127.0.0.1/32 trust\n' >> "$PGDATA/pg_hba.conf"`);
        await this.sql(5432, "SELECT pg_reload_conf()");
        await this.postgres(`pg_basebackup --checkpoint=fast -h 127.0.0.1 -p 5432 -U ${POSTGRES_USER} -D ${standby} -R -X stream`);
        // Bound the two servers' footprint within the existing container's CPU/memory budget.
        await this.postgres(`pg_ctl -D ${standby} -l /tmp/db07-standby.log -o '-p 5433 -c shared_buffers=32MB' -w start`);
        await this.sql(5432, "ALTER SYSTEM SET synchronous_standby_names = '*'");
        await this.sql(5432, "SELECT pg_reload_conf()");
        await until("synchronous standby", async () => await this.sql(5432,
            "SELECT count(*) FROM pg_stat_replication WHERE sync_state = 'sync' AND state = 'streaming'") === "1");
        assert.equal(await this.sql(5432, "SHOW synchronous_commit"), "on");
        assert.equal(await this.sql(5433, "SELECT pg_is_in_recovery()"), "t");
        this.db.event("synchronous-pair", { synchronousCommit: "on", copies: 2, independentFailureDomains: false });
    }

    async stopPrimary(crash = false) {
        const sessions = await this.sql(5432,
            "SELECT coalesce(string_agg(pid::text, ','), '') FROM pg_stat_activity WHERE application_name IN ('vw-A','vw-B')");
        const pids = sessions ? sessions.split(",").map(Number) : [];
        if (crash) {
            await this.root('kill -KILL "$(head -1 "$PGDATA/postmaster.pid")"');
        } else {
            await this.postgres(`pg_ctl -D ${primary} -m fast -w stop`);
        }
        await this.db.backendsExited(pids);
        this.db.event("old-writer-fenced", { mode: crash ? "SIGKILL" : "fast-shutdown", appSessions: pids.length });
    }

    async promote() {
        // Before promotion, no committed WAL may be left waiting for replay. synchronous_commit=on confirms flush,
        // not replay, so wait for replay explicitly as well. A killed primary can leave the first part of a record that no
        // commit waited for, so the two never become equal. Without a receiver, recovery only pauses between its looks for
        // more WAL once it has replayed every whole record.
        await until("standby has replayed its received WAL", async () => await this.sql(5433,
            `SELECT pg_last_wal_replay_lsn() = pg_last_wal_receive_lsn() OR (NOT EXISTS (SELECT FROM pg_stat_wal_receiver)
                AND EXISTS (SELECT FROM pg_stat_activity WHERE backend_type = 'startup'
                    AND wait_event = 'RecoveryRetrieveRetryInterval'))`) === "t");
        await this.postgres(`pg_ctl -D ${standby} -w promote`);
        await this.sql(5433, "ALTER SYSTEM SET synchronous_standby_names = ''");
        await this.sql(5433, "SELECT pg_reload_conf()");
        await this.db.routeWriter(5433);
        this.db.event("writer-promoted", { port: 5433, durabilityAfterPromotion: "single-copy-lab-only" });
    }

    async returnAsStandby() {
        // Re-seed rather than rewind: both histories must be collected by the caller before this destructive step.
        await this.postgres(`rm -rf ${primary}; pg_basebackup --checkpoint=fast -h 127.0.0.1 -p 5433 -U ${POSTGRES_USER} -D ${primary} -R -X stream`);
        // postgresql.auto.conf copied from the former standby retains its port only in pg_ctl, not in the config.
        await this.postgres(`pg_ctl -D ${primary} -l /tmp/db07-primary.log -o '-p 5432 -c shared_buffers=32MB' -w start`);
        await until("old writer returns in recovery", async () => await this.sql(5432, "SELECT pg_is_in_recovery()") === "t");
        this.db.event("old-writer-returned", { role: "standby" });
    }

    async returnAsStalePrimary() {
        await this.postgres(`pg_ctl -D ${primary} -l /tmp/db07-stale-primary.log -o '-p 5432 -c shared_buffers=32MB' -w start`);
        assert.equal(await this.sql(5432, "SELECT pg_is_in_recovery()"), "f");
        await this.db.routeWriter(5432);
        this.db.event("unsafe-old-writer-returned", { role: "stale-writable-primary", finding: true });
    }

    async isolateReplication() {
        // Break only replication, retaining all application sessions to the old primary. This is deliberately unsafe.
        await this.root(`printf "host replication all 127.0.0.1/32 reject\\n" > /tmp/db07-reject; cat "$PGDATA/pg_hba.conf" >> /tmp/db07-reject; cat /tmp/db07-reject > "$PGDATA/pg_hba.conf"`);
        await this.sql(5432, "ALTER SYSTEM SET synchronous_standby_names = ''");
        await this.sql(5432, "SELECT pg_reload_conf()");
        await this.sql(5432, "SELECT pg_terminate_backend(pid) FROM pg_stat_replication");
        await until("replication is isolated", async () => await this.sql(5432, "SELECT count(*) FROM pg_stat_replication") === "0");
        this.db.event("unsafe-replication-isolation", { fenced: false, synchronousCopiesRequired: false });
    }
}
