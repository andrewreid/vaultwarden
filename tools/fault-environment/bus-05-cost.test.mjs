// Diagnostic steady recovery cost: actual unique accounts and open sockets, no real client profile.
import assert from 'node:assert/strict';
import { createPrivateKey, randomUUID, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { event, expectStatus, sqlLiteral, startBusLab } from './bus-lab.mjs';
import { Ledger, reconcile } from './ledger.mjs';
const options = { postgresPair: true, entrypoint: 'api::notifications::postgres::tests::postgres_bus_recovery_lab_replica' };
const revisionQuery = ({ kind, sql, result }) => kind === 'execute' && /SELECT .*"users"\."uuid".*"users"\."updated_at"/s.test(sql) && /^SELECT \d+$/.test(result ?? '');

for (const count of [1_000, 5_000]) {
    test(`BUS-05 recovery cost at ${count} unique connected accounts`, { timeout: 240_000 }, async (t) => {
        const { lab, client } = await startBusLab(t, `bus05-cost-${count}`, { JOB_POLL_INTERVAL_MS: '0', DATABASE_MAX_CONNS: '4' }, options);
        const { Recorder, signUp, Hub, until } = client;
        const setup = lab.ledger('cost-setup');
        class Enrollment extends Recorder {
            call(actor, method, path, opts) {
                const effect = path.includes('register/finish') ? { kind: 'user', email: opts.json.email }
                    : { kind: 'device', id: opts.form?.deviceIdentifier };
                return lab.call('A', method, path, opts, { ledger: setup, effect });
            }
        }
        const editor = await signUp(new Enrollment(lab.server('A')), 'cost-seed');
        const [header, payload] = editor.token.split('.');
        const original = JSON.parse(Buffer.from(payload, 'base64url'));
        const prefix = `cost-${randomUUID()}-`;
        const cohortLedger = new Ledger(join(lab.evidence, 'cohort.ndjson'));
        const cohort = await cohortLedger.attempt('operator', { kind: 'cohort', prefix, count }, async () => ({ status: 200, body: await lab.db.sql(`
            INSERT INTO users SELECT (jsonb_populate_record(NULL::users, to_jsonb(u) ||
                jsonb_build_object('uuid', gen_random_uuid()::text, 'email', ${sqlLiteral(prefix)} || n || '@baseline.example'))).*
            FROM users u CROSS JOIN generate_series(1, ${count}) n WHERE u.uuid=${sqlLiteral(original.sub)} RETURNING uuid`) }));
        cohortLedger.seal(1);
        const ids = cohort.body.split('\n');
        assert.equal(ids.length, count);
        const key = createPrivateKey(readFileSync(join(lab.data, 'rsa_key.pem')));
        const sockets = [];
        let next = 0;
        const started = performance.now();
        const connectionTrips = await lab.proxies.A.record(() => Promise.all(Array.from({ length: 20 }, async () => {
            while (next < ids.length) {
                const sub = ids[next++];
                const body = Buffer.from(JSON.stringify({ ...original, sub })).toString('base64url');
                const data = `${header}.${body}`;
                const token = `${data}.${sign('RSA-SHA256', Buffer.from(data), key).toString('base64url')}`;
                sockets.push({ sub, hub: await Hub.connect(t, `${lab.server('A').url}/notifications/hub?access_token=${token}`) });
            }
        })));
        const connectedMs = performance.now() - started;
        assert.equal(sockets.length, count);
        const windowStart = performance.now();
        const trips = await lab.proxies.A.record(() => delay(60_000));
        const seconds = (performance.now() - windowStart) / 1_000;
        let recoveryFrames = 0;
        for (const { hub } of sockets) {
            while (hub.hasPendingFrame) if (event(await hub.next())?.Type === 5) recoveryFrames++;
        }
        assert.equal(recoveryFrames, 0, 'no client revision-date or sync request is needed for unchanged users');
        const queries = trips.filter(revisionQuery);
        const connectionRevisionQueries = connectionTrips.filter(revisionQuery).length;
        assert.ok(connectionRevisionQueries >= count, 'each new connection reads a committed revision baseline');
        assert.ok(queries.length >= Math.ceil(count / 256) * 2, 'at least two complete reconciliation passes');
        const slots = queries.map(({ result }) => Number(result?.match(/^SELECT (\d+)$/)?.[1]));
        assert.ok(slots.every((n) => n <= 256), 'bounded indexed revision batches');
        lab.event('bus05-cost-result', { connectedAccounts: count, sockets: count, connectedMs, seconds,
            connectionRevisionQueries, connectionDatabaseRoundTrips: connectionTrips.length,
            revisionBatchQueries: queries.length, revisionBatchQueriesPerSecond: queries.length / seconds,
            recordedDatabaseRoundTrips: trips.length, recordedDatabaseRoundTripsPerSecond: trips.length / seconds,
            executedStatements: trips.filter(({ kind }) => kind === 'execute').length,
            clientSyncRequestsPerSecond: 0, clientRevisionRequestsPerSecond: 0,
            recoveryFrames, clientRevisionRequests: 0, clientSyncRequests: 0, queryBatchMaximum: Math.max(...slots) });
        lab.seal(setup);
        const cohortReport = await reconcile(cohortLedger.path, async () => (await lab.db.sql(`SELECT count(*) FROM users WHERE email LIKE ${sqlLiteral(prefix + '%')}`)) === String(count) ? 'present' : 'partial');
        const setupReport = await reconcile(setup.path, async (effect) => {
            if (effect.kind === 'cohort') return (await lab.db.sql(`SELECT count(*) FROM users WHERE email LIKE ${sqlLiteral(prefix + '%')}`)) === String(count) ? 'present' : 'partial';
            if (effect.kind === 'user') return (await lab.db.sql(`SELECT count(*) FROM users WHERE email=${sqlLiteral(effect.email)}`)) === '1' ? 'present' : 'absent';
            return (await lab.db.sql(`SELECT count(*) FROM devices WHERE uuid=${sqlLiteral(effect.id)}`)) === '1' ? 'present' : 'absent';
        });
        lab.event('bus05-cost-ledger-reconciled', { cohort: cohortReport, setup: setupReport });
    });
}
