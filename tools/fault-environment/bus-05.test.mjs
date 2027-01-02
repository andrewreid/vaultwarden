// BUS-05: real HTTP/WebSocket clients, off-system ledger, no replay assumption.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { createPrivateKey, randomUUID, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { event, expectStatus, sqlLiteral, startBusLab } from './bus-lab.mjs';
import { reconcile } from './ledger.mjs';

const options = { postgresPair: true, entrypoint: 'api::notifications::postgres::tests::postgres_bus_recovery_lab_replica' };
const settings = { JOB_POLL_INTERVAL_MS: '0', DATABASE_MAX_CONNS: '4', DATABASE_MIN_CONNS: '2' };
const lost = 'PostgreSQL notification subscription lost';
const restored = 'PostgreSQL notification subscription restored; requested refresh';
const reached = (fault) => Promise.race([fault.held, delay(8_000).then(() => { throw new Error('fault boundary not reached'); })]);

async function setup(t, name) {
    const env = await startBusLab(t, name, settings, options);
    const { lab, client } = env;
    const { Recorder, signUp, encrypted, Hub, until } = client;
    const ledger = lab.ledger(name);
    class Enrollment extends Recorder {
        call(actor, method, path, opts) {
            return lab.call('A', method, path, opts, { ledger, effect: path.includes('register/finish') ? { kind: 'user', email: opts.json.email } : { kind: 'device', device: opts.form?.deviceIdentifier } });
        }
    }
    const editor = await signUp(new Enrollment(lab.server('A')), name);
    const auth = { token: editor.token };
    const caches = new WeakMap();
    const sockets = async (replica, ctx) => {
        const socket = await Hub.connect(ctx, `${lab.server(replica).url}/notifications/hub?access_token=${editor.token}`);
        const lastSync = Date.now();
        const vault = expectStatus(await lab.call(replica, 'GET', '/api/sync', auth), 200);
        caches.set(socket, { lastSync, vault });
        return socket;
    };
    const write = (replica, marker = randomUUID()) => lab.call(replica, 'POST', '/api/ciphers', {
        ...auth, json: { type: 2, name: encrypted(marker), secureNote: { type: 0 } },
    }, { ledger, effect: { kind: 'cipher', marker } });
    const nextRefresh = async (socket, timeout = 60_000) => {
        const end = performance.now() + timeout;
        while (performance.now() < end) {
            const frame = await socket.next(end - performance.now());
            if (event(frame)?.Type === 17) return event(frame);
        }
        assert.fail('refresh deadline');
    };
    const converge = async (socket, replica, id, revision, start) => {
        const hint = await nextRefresh(socket);
        assert.equal(hint.ContextId, null);
        assert.equal(hint.Payload.UserId, editor.account.id ?? expectStatus(await lab.call(replica, 'GET', '/api/accounts/profile', auth), 200).id);
        assert.equal(hint.Type,17,'the pinned socket clients force fullSync(true), independent of lastSync');
        const sync = expectStatus(await lab.call(replica, 'GET', '/api/sync', auth), 200);
        const item = sync.ciphers.find((item) => item.id === id);
        assert.ok(item, 'client holds the missed item after its recovery hint');
        assert.equal(item.revisionDate, revision, 'client holds the fixed committed revision R');
        const elapsedMs = performance.now() - start;
        assert.ok(elapsedMs <= 60_000, `N2 took ${elapsedMs}ms`);
        return elapsedMs;
    };
    const finish = async () => {
        lab.seal(ledger);
        const report = await reconcile(ledger.path, async (effect, witness) => {
            if (effect.kind === 'user') return (await lab.db.sql(`SELECT count(*) FROM users WHERE email=${sqlLiteral(effect.email)}`)) === '1' ? 'present' : 'absent';
            if (effect.kind === 'device') return (await lab.db.sql(`SELECT count(*) FROM devices WHERE uuid=${sqlLiteral(effect.device)}`)) === '1' ? 'present' : 'absent';
            if (effect.kind === 'request') return (await lab.db.sql(`SELECT count(*) FROM auth_requests WHERE uuid=${sqlLiteral(witness?.id ?? effect.id)}`)) === '1' ? 'present' : 'absent';
            if (effect.kind === 'approval') {
                return (await lab.db.sql(`SELECT approved FROM auth_requests WHERE uuid=${sqlLiteral(effect.id)}`)) === 't' ? 'present' : 'absent';
            }
            return (await lab.db.sql(`SELECT count(*) FROM ciphers WHERE name=${sqlLiteral(encrypted(effect.marker))}`)) === '1' ? 'present' : 'absent';
        });
        assert.equal(report.results.filter((r) => r.classification === 'acknowledged-and-LOST').length, 0);
        lab.event('bus05-ledger-reconciled', report);
    };
    return { ...env, editor, auth, ledger, sockets, write, nextRefresh, converge, finish, Hub, until, encrypted, Enrollment };
}

test('BUS-05 production revision edges form one chain under contention', {timeout: 120_000}, async (t) => {
    const {lab,bin} = await startBusLab(t,'bus05-chain',settings,options);
    const url = new URL(lab.db.url('chain'));
    url.searchParams.set('sslmode','disable');
    const {stdout} = await promisify(execFile)(bin,['--exact','api::notifications::postgres::tests::postgres_bus_revision_edges_form_one_chain','--ignored','--nocapture'], {
        timeout:60_000, env:{...process.env,ENV_FILE:'/dev/null',DATABASE_URL:url.href,
            VW_BUS03_TEST_DATABASE_URL:url.href,DATABASE_MIN_CONNS:'1',DATABASE_MAX_CONNS:'4'}
    });
    assert.match(stdout,/1 passed; 0 failed/);
    lab.event('bus05-production-chain',{paths:['single-user flush','multi-user flush','Send autocommit CTE'],transactions:120,futureRevision:true,stdout});
});

const repetitions = Number(process.env.VW_BUS05_REPETITIONS ?? 5);
assert.ok(Number.isInteger(repetitions) && repetitions >= 1 && repetitions <= 5);

test('BUS-05 rejects a signed token for an absent account without a storage failure', { timeout: 60_000 }, async (t) => {
    const e = await setup(t, 'bus05-absent-account');
    const [header, payload] = e.editor.token.split('.');
    const body = Buffer.from(JSON.stringify({ ...JSON.parse(Buffer.from(payload, 'base64url')), sub: randomUUID() })).toString('base64url');
    const data = `${header}.${body}`;
    const key = createPrivateKey(readFileSync(join(e.lab.data, 'rsa_key.pem')));
    const token = `${data}.${sign('RSA-SHA256', Buffer.from(data), key).toString('base64url')}`;
    assert.equal(await e.client.upgradeStatus(`${e.lab.server('A').url}/notifications/hub?access_token=${token}`), 401);
    await e.finish();
});

for (let repetition = 1; repetition <= repetitions; repetition++) {
test(`BUS-05 reset gap preserves sockets, recovers missed revision and anonymous approval #${repetition}`, { timeout: 120_000 }, async (t) => {
    const e = await setup(t, 'bus05-reset');
    const { lab, editor, auth, Hub, until } = e;
    const requester = new e.Enrollment(lab.server('A')).device(editor.account, 'requester');
    expectStatus(await requester.login(), 200);
    const [a, b] = await Promise.all([e.sockets('A', t), e.sockets('B', t)]);
    const pending = expectStatus(await lab.call('A', 'POST', '/api/auth-requests', { json: {
        email: editor.account.email, deviceIdentifier: requester.id, publicKey: 'a2V5', accessCode: 'synthetic-code',
    } }, { ledger: e.ledger, effect: { kind: 'request', id: 'request-created' }, witness: ({ id }) => ({ id }) }), 200);
    const anonymous = await Hub.connect(t, `${lab.server('A').url}/notifications/anonymous-hub?token=${pending.id}`);
    const block = lab.proxies.A.interrupt('hold', /^LISTEN vaultwarden_bus$/, { always: true });
    const before = await e.pid('A', 'listen');
    const interruptedAt = performance.now();
    assert.equal(await lab.db.sql(`SELECT pg_terminate_backend(${before})`), 't');
    await until('gap detected on A', () => lab.server('A').log.includes(lost));
    const detectedMs = performance.now() - interruptedAt;
    await reached(block);
    const item = expectStatus(await e.write('B'), 200);
    expectStatus(await lab.call('B', 'PUT', `/api/auth-requests/${pending.id}`, { ...auth, json: {
        deviceIdentifier: editor.id, key: e.encrypted('approved key'), masterPasswordHash: null, requestApproved: true,
    } }, { ledger: e.ledger, effect: { kind: 'approval', id: pending.id } }), 200);
    const polls = [];
    for (const replica of ['A', 'B']) {
        const pollAt = performance.now();
        const answer = expectStatus(await lab.call(replica, 'GET', `/api/auth-requests/${pending.id}/response?code=synthetic-code`), 200);
        assert.equal(answer.requestApproved, true, 'N4 first poll after approval, independent of bus');
        polls.push({ replica, approved: true, elapsedMs: performance.now() - pollAt });
        const refused = await lab.call(replica, 'GET', `/api/auth-requests/${pending.id}/response?code=wrong`);
        assert.equal(refused.status, 400, 'the hint does not bypass access-code checks');
    }
    const usable = performance.now();
    lab.proxies.A.clear();
    await until('fresh subscribed session on A', async () => (await e.pid('A', 'listen')) !== before && lab.server('A').log.includes(restored), 30_000);
    const subscribedMs = performance.now() - usable;
    const convergedMs = await e.converge(a, 'A', item.id, item.revisionDate, usable);
    assert.ok(convergedMs < 10_000,'restoration comparison must beat the periodic backstop');
    let approval;
    await until('anonymous approval recovery frame', async () => {
        if (!anonymous.hasPendingFrame) return false;
        approval = event(await anonymous.next());
        return approval?.Type === 16;
    }, 60_000);
    assert.equal(approval.Payload.Id, pending.id);
    assert.deepEqual(Object.keys(approval.Payload).sort(), ['Id', 'UserId']);
    lab.event('bus05-reset-result', { detectedMs, subscribedMs, convergedMs, approvalMs: performance.now() - usable, polls, socketStayedConnected: true });
    await lab.replicaFault('A', 'restart');
    const restartAt = performance.now();
    const replacement = await Hub.connect(t, `${lab.server('A').url}/notifications/anonymous-hub?token=${pending.id}`);
    let replaced;
    await until('approval after requester replica replacement', async () => {
        if (!replacement.hasPendingFrame) return false;
        replaced = event(await replacement.next());
        return replaced?.Type === 16;
    }, 60_000);
    assert.equal(replaced.Payload.Id, pending.id);
    assert.equal(expectStatus(await lab.call('B', 'GET', `/api/auth-requests/${pending.id}/response?code=synthetic-code`), 200).requestApproved, true);
    lab.event('bus05-replaced-requester', { approvalMs: performance.now() - restartAt, retrievedOnOtherReplica: true });
    const restarted = expectStatus(await lab.call('A', 'POST', '/api/auth-requests', { json: {
        email: editor.account.email, deviceIdentifier: requester.id, publicKey: 'a2V5', accessCode: 'restart-code',
    } }, { ledger: e.ledger, effect: { kind: 'request' }, witness: ({ id }) => ({ id }) }), 200);
    assert.notEqual(restarted.id, pending.id, 'a clean restart creates a new challenge, rather than replaying an old mutation');
    const waiting = expectStatus(await lab.call('B', 'GET', '/api/auth-requests/pending', auth), 200);
    assert.ok(waiting.data.some(({ id }) => id === restarted.id), 'an approver can retrieve unapproved requests without a prompt hint');
    const freshAnonymous = await Hub.connect(t, `${lab.server('A').url}/notifications/anonymous-hub?token=${restarted.id}`);
    expectStatus(await lab.call('B', 'PUT', `/api/auth-requests/${restarted.id}`, { ...auth, json: {
        deviceIdentifier: editor.id, key: e.encrypted('restart approved key'), masterPasswordHash: null, requestApproved: true,
    } }, { ledger: e.ledger, effect: { kind: 'approval', id: restarted.id } }), 200);
    const restartApprovedAt = performance.now();
    let freshAnswer;
    await until('fresh approval after clean flow restart', async () => {
        if (!freshAnonymous.hasPendingFrame) return false;
        freshAnswer = event(await freshAnonymous.next());
        return freshAnswer?.Type === 16;
    }, 60_000);
    assert.equal(freshAnswer.Payload.Id, restarted.id);
    assert.equal(expectStatus(await lab.call('B', 'GET', `/api/auth-requests/${restarted.id}/response?code=restart-code`), 200).requestApproved, true);
    lab.event('bus05-clean-request-restart', { approvalMs: performance.now() - restartApprovedAt, pendingListReadable: true });
    // The second replica also has an open socket; the first fresh hint proves it still receives ordinary traffic.
    const fresh = expectStatus(await e.write('A'), 200);
    await until('fresh update on B', async () => b.hasPendingFrame && event(await b.next())?.Payload?.Id === fresh.id);
    await e.finish();
});

test(`BUS-05 periodic revision comparison repairs an origin killed after commit before publication #${repetition}`, { timeout: 120_000 }, async (t) => {
    const e = await setup(t, 'bus05-origin');
    const { lab, until } = e;
    const socket = await e.sockets('B', t);
    const marker = randomUUID();
    const preCommit = lab.proxies.A.interrupt('hold-both', /^COMMIT$/);
    const writing = e.write('A', marker);
    const recording = lab.proxies.A.record(() => writing);
    await reached(preCommit);
    const oldState = expectStatus(await lab.call('B','GET','/api/sync',e.auth),200);
    const lastSync = Date.now() + 60_000; // Also exercise a client clock ahead of the server.
    const held = preCommit;
    preCommit.release();
    await reached({held: preCommit.afterHeld});
    assert.equal(held.completed, 'COMMIT', 'the database committed before the client can resume and publish');
    const id = await lab.db.sql(`SELECT uuid FROM ciphers WHERE name=${sqlLiteral(e.encrypted(marker))}`);
    assert.match(id, /^[\da-f-]{36}$/);
    const revision = expectStatus(await lab.call('B', 'GET', `/api/ciphers/${id}`, e.auth), 200).revisionDate;
    const start = performance.now();
    const accountRevision = expectStatus(await lab.call('B','GET','/api/accounts/revision-date',e.auth),200);
    assert.ok(accountRevision < lastSync,'a non-forcing hint would be ignored');
    assert.ok(!oldState.ciphers.some((item) => item.id === id),'the completed pre-commit sync has stale data');
    await lab.replicaFault('A', 'kill');
    lab.proxies.A.clear();
    const outcome = await writing;
    const trips = await recording;
    assert.ok(!trips.some(({ sql }) => /pg_notify/.test(sql)), 'no NOTIFY was attempted before the origin stopped');
    assert.equal(outcome.outcome, 'ambiguous-no-response', 'lost HTTP reply is not replayed');
    assert.ok(!lab.server('B').log.includes(lost), 'B has no listener fault to reveal the missing event');
    const convergedMs = await e.converge(socket, 'B', id, revision, start);
    lab.event('bus05-undetectable-origin-loss', { convergedMs, listenerInterrupted: false, replayed: false });
    await e.finish();
});

test(`BUS-05 writer change leaves a live read-only old listener and subscribes on the promoted writer #${repetition}`, { timeout: 150_000 }, async (t) => {
    const e = await setup(t, 'bus05-writer');
    const { lab, until } = e;
    const { WriterPair } = await import('./writer-pair.mjs');
    const pair = new WriterPair(lab.db);
    const [a, b] = await Promise.all([e.sockets('A', t), e.sockets('B', t)]);
    await pair.seed();
    const oldListeners = await pair.sql(5432, "SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'vw-_-bus-listen'");
    assert.equal(oldListeners, '2');
    const demotedAt = performance.now();
    // A live read-only server still accepts TCP and SELECT 1; it must lose both subscriptions by role probe.
    await pair.sql(5432, "ALTER SYSTEM SET default_transaction_read_only='on'");
    await pair.sql(5432, 'SELECT pg_reload_conf()');
    await until('live demoted writer loses its listener sessions', async () =>
        (await pair.sql(5432, "SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'vw-_-bus-listen'")) === '0', 10_000);
    const roleDetectedMs = performance.now() - demotedAt;
    assert.equal(await pair.sql(5432, 'SELECT 1'), '1');
    assert.equal(await e.client.upgradeStatus(`${lab.server('A').url}/notifications/hub?access_token=${e.editor.token}`), 503, 'an unverified baseline fails retryably, not as a credential rejection');
    const blocks = ['A', 'B'].map((replica) => lab.proxies[replica].interrupt('hold', /^LISTEN vaultwarden_bus$/, { always: true }));
    await pair.stopPrimary();
    await pair.promote();
    await pair.returnAsStandby();
    await Promise.all(blocks.map(reached));
    const item = expectStatus(await e.write('B'), 200);
    const usable = performance.now();
    lab.proxies.A.clear();
    lab.proxies.B.clear();
    for (const replica of ['A', 'B']) {
        await until(`${replica} LISTEN on new writer`, async () =>
            (await pair.sql(5433, `SELECT count(*) FROM pg_stat_activity WHERE application_name='vw-${replica}-bus-listen'`)) === '1' && lab.server(replica).log.includes(restored), 30_000);
    }
    const subscribedMs = performance.now() - usable;
    for (const replica of ['A', 'B']) {
        assert.equal(await e.client.upgradeStatus(`${lab.server(replica).url}/notifications/hub?access_token=${e.editor.token}`), 101);
        assert.equal(await e.client.upgradeStatus(`${lab.server(replica).url}/notifications/anonymous-hub?token=${randomUUID()}`), 101);
    }
    const converged = await Promise.all([e.converge(a, 'A', item.id, item.revisionDate, usable), e.converge(b, 'B', item.id, item.revisionDate, usable)]);
    // Route new sessions to a live demoted node while existing writer listeners remain; then terminate them.
    await lab.db.routeWriter(5432);
    await pair.sql(5433, "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name LIKE 'vw-_-bus-listen'");
    await delay(1_000);
    assert.equal(await pair.sql(5432, "SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'vw-_-bus-listen'"), '0', 'a standby must not become a subscribed listener');
    await lab.db.routeWriter(5433);
    for (const replica of ['A', 'B']) await until(`${replica} resubscribed again`, async () => (await e.pid(replica, 'listen')));
    lab.event('bus05-writer-result', { roleDetectedMs, subscribedMs, convergedMs: Math.max(...converged), oldStandbyRefused: true });
    await e.finish();
});

}

test('BUS-05 revision backstop covers folders, Sends and organization recipients with no published hint', { timeout: 120_000 }, async (t) => {
    const e = await setup(t, 'bus05-types');
    const { lab, client, editor, auth, ledger, encrypted } = e;
    const mutate = (path, json, effect) => lab.call('A', 'POST', path, { ...auth, json }, { ledger, effect, witness: ({ id }) => ({ id }) });
    const org = expectStatus(await mutate('/api/organizations', { name: 'Recovery org', billingEmail: editor.account.email,
        collectionName: encrypted('collection'), key: encrypted('org-key'), planType: 0 }, { kind: 'org' }), 200);
    const collection = expectStatus(await lab.call('A', 'GET', `/api/organizations/${org.id}/collections`, auth), 200).data[0];
    class Enrollment extends client.Recorder {
        call(actor, method, path, opts) {
            return lab.call('B', method, path, opts, { ledger, effect: path.includes('register/finish')
                ? { kind: 'user', email: opts.json.email } : { kind: 'device', device: opts.form?.deviceIdentifier } });
        }
    }
    const member = await client.signUp(new Enrollment(lab.server('B')), 'recovery-member');
    const memberId = expectStatus(await lab.call('B', 'GET', '/api/accounts/profile', { token: member.token }), 200).id;
    // The lab disables mail only for this restart; invitation auto-accept follows the existing standalone fixture.
    await lab.replicaFault('A', 'restart', { _ENABLE_SMTP: 'false' });
    expectStatus(await mutate(`/api/organizations/${org.id}/users/invite`, { emails: [member.account.email], type: 2,
        groups: [], collections: [{ id: collection.id, readOnly: false, hidePasswords: false, manage: false }], permissions: {},
    }, { kind: 'membership', user: memberId, org: org.id }), 200);
    const members = expectStatus(await lab.call('A', 'GET', `/api/organizations/${org.id}/users`, auth), 200).data;
    const membership = members.find((entry) => entry.email === member.account.email);
    expectStatus(await mutate(`/api/organizations/${org.id}/users/${membership.id}/confirm`, { key: encrypted('member-org-key') },
        { kind: 'membership', user: memberId, org: org.id }), 200);
    const ownerLastSync = Date.now();
    const ownerSocket = await e.sockets('B', t);
    const memberSocket = await client.Hub.connect(t, `${lab.server('B').url}/notifications/hub?access_token=${member.token}`);
    const memberLastSync = Date.now();
    expectStatus(await lab.call('B', 'GET', '/api/sync', { token: member.token }), 200);
    await lab.replicaFault('A', 'restart', { ENABLE_WEBSOCKET: 'false', _ENABLE_SMTP: 'false' });
    const start = performance.now();
    const folder = expectStatus(await mutate('/api/folders', { name: encrypted('missed folder') }, { kind: 'folder' }), 200);
    const send = expectStatus(await mutate('/api/sends', { type: 0, authType: 2, key: encrypted('send-key'), name: encrypted('missed send'),
        text: { text: encrypted('send-text'), hidden: false }, deletionDate: new Date(Date.now() + 86_400_000).toISOString(),
        disabled: false, hideEmail: false }, { kind: 'send' }), 200);
    const marker = randomUUID();
    const shared = expectStatus(await mutate('/api/ciphers/create', { cipher: { type: 2, organizationId: org.id,
        name: encrypted(marker), secureNote: { type: 0 } }, collectionIds: [collection.id] }, { kind: 'cipher', marker }), 200);
    assert.equal(await e.pid('A', 'publish'), undefined, 'the origin published none of these changes');
    await Promise.all([e.nextRefresh(ownerSocket), e.nextRefresh(memberSocket)]);
    assert.ok(expectStatus(await lab.call('B', 'GET', '/api/accounts/revision-date', auth), 200) > ownerLastSync,
        'the owner revision moves beyond its pre-write client cache');
    assert.ok(expectStatus(await lab.call('B', 'GET', '/api/accounts/revision-date', { token: member.token }), 200) > memberLastSync,
        'the organization recipient revision triggers the official fullSync(false) path');
    const owner = expectStatus(await lab.call('B', 'GET', '/api/sync', auth), 200);
    assert.equal(owner.folders.find(({ id }) => id === folder.id)?.name, folder.name);
    assert.equal(owner.sends.find(({ id }) => id === send.id)?.name, send.name);
    const recipient = expectStatus(await lab.call('B', 'GET', '/api/sync', { token: member.token }), 200);
    assert.equal(recipient.ciphers.find(({ id }) => id === shared.id)?.revisionDate, shared.revisionDate);
    assert.ok(performance.now() - start <= 60_000);
    lab.event('bus05-revision-types', { convergedMs: performance.now() - start, folder: true, send: true,
        organizationRecipient: true, publisherConnections: 0 });
    lab.seal(ledger);
    const report = await reconcile(ledger.path, async (effect, witness) => {
        const tables = { org: 'organizations', folder: 'folders', send: 'sends' };
        if (tables[effect.kind]) return (await lab.db.sql(`SELECT count(*) FROM ${tables[effect.kind]} WHERE uuid=${sqlLiteral(witness.id)}`)) === '1' ? 'present' : 'absent';
        if (effect.kind === 'user') return (await lab.db.sql(`SELECT count(*) FROM users WHERE email=${sqlLiteral(effect.email)}`)) === '1' ? 'present' : 'absent';
        if (effect.kind === 'device') return (await lab.db.sql(`SELECT count(*) FROM devices WHERE uuid=${sqlLiteral(effect.device)}`)) === '1' ? 'present' : 'absent';
        if (effect.kind === 'membership') return (await lab.db.sql(`SELECT count(*) FROM users_organizations WHERE user_uuid=${sqlLiteral(effect.user)} AND org_uuid=${sqlLiteral(effect.org)} AND status=2`)) === '1' ? 'present' : 'absent';
        return (await lab.db.sql(`SELECT count(*) FROM ciphers WHERE name=${sqlLiteral(encrypted(effect.marker))}`)) === '1' ? 'present' : 'absent';
    });
    lab.event('bus05-ledger-reconciled', report);
});
