// BUS-05: real HTTP/WebSocket clients, off-system ledger, no replay assumption.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { createPrivateKey, randomUUID, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { availableParallelism } from 'node:os';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { event, expectStatus, sqlLiteral, startBusLab } from './bus-lab.mjs';
import { Ledger, reconcile } from './ledger.mjs';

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
            if ([5,17].includes(event(frame)?.Type) && event(frame).ContextId === null) {
                assert.equal(event(frame).Type,17,'recovery must force the pinned client sync');
                return event(frame);
            }
        }
        assert.fail('refresh deadline');
    };
    const converge = async (socket, replica, id, revision, start) => {
        const hint = await nextRefresh(socket);
        assert.equal(hint.ContextId, null);
        assert.equal(hint.Payload.UserId, editor.account.id ?? expectStatus(await lab.call(replica, 'GET', '/api/accounts/profile', auth), 200).id);
        assert.equal(hint.Type,17,'the pinned socket clients force fullSync(true), independent of lastSync');
        const refreshed=expectStatus(await lab.call(replica,'POST','/identity/connect/token',{
            form:{grant_type:'refresh_token',client_id:'web',refresh_token:editor.refreshToken}
        },{ledger,effect:{kind:'device',device:editor.id}}),200);
        editor.refreshToken=refreshed.refresh_token;
        auth.token=refreshed.access_token;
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
            if (effect.kind === 'revision') {
                const revision=Number(await lab.db.sql(`SELECT floor(extract(epoch FROM updated_at)*1000)::bigint FROM users WHERE uuid=${sqlLiteral(effect.user)}`));
                return revision>=effect.minimum?'present':'absent';
            }
            if (effect.kind === 'consumed') return (await lab.db.sql(`SELECT authentication_date IS NOT NULL FROM auth_requests WHERE uuid=${sqlLiteral(effect.id)}`))==='t'?'present':'absent';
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
    lab.event('bus05-production-chain',{paths:['single-user flush','multi-user flush','Send autocommit CTE','autocommit revision bridge'],transactions:160,futureRevision:true,stdout});
});

test('BUS-05 writer admission refuses an unregistered or demoted listener',{timeout:60_000},async(t)=>{
    const {lab,bin}=await startBusLab(t,'bus05-writer-probe',settings,options);
    const url=new URL(lab.db.url('probe'));url.searchParams.set('sslmode','disable');
    const {stdout}=await promisify(execFile)(bin,['--exact','api::notifications::postgres::tests::postgres_bus_writer_probe_rejects_read_only','--ignored','--nocapture'],{
        timeout:20_000,env:{...process.env,ENV_FILE:'/dev/null',VW_BUS03_TEST_DATABASE_URL:url.href},
    });
    assert.match(stdout,/1 passed; 0 failed/);
});

test('BUS-05 a frame between baseline read and registration stays uncovered',{timeout:60_000},async(t)=>{
    const e=await setup(t,'bus05-registration');const {lab}=e;
    const hold=lab.proxies.A.interrupt('hold-after',/^SELECT "users"\."uuid", "users"\."updated_at"/);
    const connecting=e.Hub.connect(t,`${lab.server('A').url}/notifications/hub?access_token=${e.editor.token}`);
    await reached(hold);
    const written=expectStatus(await e.write('B'),200);
    await delay(100);lab.proxies.A.clear();
    const socket=await connecting;await compareNow(lab);
    const start=performance.now();await e.converge(socket,'A',written.id,written.revisionDate,start);
    lab.event('bus05-registration-gap',{recovered:true});await e.finish();
});

const repetitions = Number(process.env.VW_BUS05_REPETITIONS ?? 5);
const resetRepetitions = Number(process.env.VW_BUS05_RESET_REPETITIONS ?? repetitions);
assert.ok(Number.isInteger(resetRepetitions) && resetRepetitions >= 1 && resetRepetitions <= 100);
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

test('BUS-05 delayed publication across resubscription needs no forcing hint', {timeout: 90_000}, async(t) => {
    const e = await setup(t, 'bus05-delayed-publication'); const {lab,until} = e;
    const socket = await e.sockets('A',t);
    const listen = lab.proxies.A.interrupt('hold', /^LISTEN vaultwarden_bus$/, {always:true});
    const before = await e.pid('A','listen');
    await lab.db.sql(`SELECT pg_terminate_backend(${before})`); await reached(listen);
    const publish = lab.proxies.B.interrupt('hold', /^SELECT pg_catalog.pg_notify/);
    const item = expectStatus(await e.write('B'),200); await reached(publish);
    lab.proxies.A.clear();
    await until('A subscribed before delayed publication',()=>lab.server('A').log.includes(restored),30_000);
    publish.release();
    const frames=[],next=socket.next.bind(socket);
    socket.next=async(...args)=>{const frame=await next(...args),update=event(frame);
        frames.push({type:update?.Type??frame[0],id:update?.Payload?.Id});return frame;};
    // Run the original forcing-only predicate: it discards the ordinary frame, then times out.
    // Two maximum comparison cycles (23s + 2s read + 3s grace + 100ms tick each) fit in 60s.
    await assert.rejects(e.nextRefresh(socket,60_000),/Timed out waiting until the hub sends a message/);
    assert.ok(frames.some(({type,id})=>type===1&&id===item.id));
    assert.ok(frames.every(({type})=>type!==17));
    const sync=expectStatus(await lab.call('A','GET','/api/sync',e.auth),200);
    assert.equal(sync.ciphers.find(({id})=>id===item.id)?.revisionDate,item.revisionDate);
    lab.event('bus05-delayed-publication-result',{ordinaryType:1,forcingHints:0,observationMs:60_000,
        authoritativeRetrieval:true,frames}); await e.finish();
});

for (let repetition = 1; repetition <= resetRepetitions; repetition++) {
test(`BUS-05 reset gap preserves sockets, recovers missed revision and anonymous approval #${repetition}`, { timeout: 120_000 }, async (t) => {
    const e = await setup(t, 'bus05-reset');
    const { lab, editor, auth, Hub, until } = e;
    lab.event('bus05-reset-runner',{repetition,availableCpus:availableParallelism()});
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
    lab.event('bus05-reset-stage', {repetition,stage:'gap-detected',detectedMs});
    await reached(block);
    let item;
    const publications = await lab.proxies.B.record(async (trips) => {
        item = expectStatus(await e.write('B'), 200);
        expectStatus(await lab.call('B', 'PUT', `/api/auth-requests/${pending.id}`, { ...auth, json: {
            deviceIdentifier: editor.id, key: e.encrypted('approved key'), masterPasswordHash: null, requestApproved: true,
        } }, { ledger: e.ledger, effect: { kind: 'approval', id: pending.id } }), 200);
        // HTTP success only enqueues publications. Keep A unsubscribed until the broker has
        // completed all three: cipher, anonymous approval and authenticated approval.
        await until('three publications completed while A is unsubscribed', () => trips.filter(({kind,sql,result,elapsedMs}) =>
            kind === 'execute' && /^SELECT pg_catalog.pg_notify/.test(sql) && result === 'SELECT 1' && Number.isFinite(elapsedMs)).length === 3, 8_000);
    });
    lab.event('bus05-reset-publication-barrier', { completed: publications.filter(({kind,sql,result,elapsedMs}) =>
        kind === 'execute' && /^SELECT pg_catalog.pg_notify/.test(sql) && result === 'SELECT 1' && Number.isFinite(elapsedMs)).length });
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
    lab.event('bus05-reset-stage',{repetition,stage:'resubscribed',subscribedMs});
    const frames = [], next = a.next.bind(a);
    a.next = async (...args) => { const frame = await next(...args); const update = event(frame);
        frames.push({ type: update?.Type ?? frame[0], id: update?.Payload?.Id }); return frame; };
    let convergedMs;
    try { convergedMs = await e.converge(a, 'A', item.id, item.revisionDate, usable); }
    finally {
        const disposition = frames.some(({type})=>type===17) ? 'hinted' :
            frames.some(({type,id})=>type===1 && id===item.id) ? 'ordinary' : 'neither';
        lab.event('bus05-reset-revision-frames', {repetition,frames,disposition,elapsedMs:performance.now()-usable});
        assert.notEqual(disposition,'neither','changed account must receive its ordinary frame or forcing hint');
    }
    assert.ok(convergedMs < 10_000,'restoration comparison must beat the periodic backstop');
    let approval;
    await until('anonymous approval recovery frame', async () => {
        if (!anonymous.hasPendingFrame) return false;
        approval = event(await anonymous.next());
        return approval?.Type === 16;
    }, 60_000);
    assert.equal(approval.Payload.Id, pending.id);
    assert.deepEqual(Object.keys(approval.Payload).sort(), ['Id', 'UserId']);
    assert.ok(convergedMs<8_000,'restoration requests a comparison immediately, before the periodic backstop');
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

}

for (let repetition = 1; repetition <= repetitions; repetition++) {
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
    const later=expectStatus(await e.write('B'),200);
    oldState.ciphers.push(later);
    assert.ok(!oldState.ciphers.some((item)=>item.id===id),'the client knows the later edit but still lacks the earlier one');
    const laterFrame=event(await socket.next());assert.equal(laterFrame.Payload.Id,later.id);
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
    const unchanged=await e.client.signUp(new e.Enrollment(lab.server('A')),'unchanged-writer-control');
    const control=await e.Hub.connect(t,`${lab.server('A').url}/notifications/hub?access_token=${unchanged.token}`);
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
    const blocks = [lab.proxies.A.interrupt('hold', /^LISTEN vaultwarden_bus$/, {always:true})];
    await pair.stopPrimary();
    await pair.promote();
    await pair.returnAsStandby();
    await Promise.all(blocks.map(reached));
    const publication=lab.proxies.B.interrupt('hold-after',/^SELECT pg_catalog.pg_notify/);
    const item = expectStatus(await e.write('B'), 200);
    await reached(publication);
    const usable = performance.now();
    lab.proxies.B.clear();
    lab.proxies.A.clear();
    for (const replica of ['A', 'B']) {
        await until(`${replica} LISTEN on new writer`, async () =>
            (await pair.sql(5433, `SELECT count(*) FROM pg_stat_activity WHERE application_name='vw-${replica}-bus-listen'`)) === '1' && lab.server(replica).log.includes(restored), 30_000);
    }
    const subscribedMs = performance.now() - usable;
    for (const replica of ['A', 'B']) {
        assert.equal(await e.client.upgradeStatus(`${lab.server(replica).url}/notifications/hub?access_token=${e.editor.token}`), 101);
        assert.equal(await e.client.upgradeStatus(`${lab.server(replica).url}/notifications/anonymous-hub?token=${randomUUID()}`), 101);
    }
    const ordinary=event(await b.next());assert.equal(ordinary.Payload.Id,item.id);
    assert.equal(expectStatus(await lab.call('B','GET',`/api/ciphers/${item.id}`,e.auth),200).revisionDate,item.revisionDate);
    const converged=[await e.converge(a,'A',item.id,item.revisionDate,usable)];
    await delay(1_100);
    assert.ok(!b.hasPendingFrame,'the origin covered its own frame and needs no recovery');
    assert.ok(!control.hasPendingFrame,'the unchanged account on the interrupted replica needs no recovery');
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

const compareNow = (lab) => lab.db.sql(`SELECT pg_notify('vaultwarden_bus',${sqlLiteral(JSON.stringify([2,randomUUID(),randomUUID(),{k:'g'}]))})`);
async function noRecovery(hub,duration) {
    const end=performance.now()+duration;
    while(performance.now()<end) {
        try {const frame=await hub.next(end-performance.now());assert.notEqual(event(frame)?.Type,17,'no uncaused recovery');}
        catch(error){if(error.message==='Timed out waiting until the hub sends a message')break;throw error;}
    }
}
test('BUS-05 a held or failed comparison cannot stop delivery, listener recovery or graceful shutdown',{timeout:100_000},async(t)=>{
    const e=await setup(t,'bus05-read-isolation');const {lab,until}=e;
    const [a,b]=await Promise.all([e.sockets('A',t),e.sockets('B',t)]);
    const hold=lab.proxies.A.interrupt('hold',/^SELECT uuid, \(extract\(epoch FROM updated_at\)/,{always:true});
    await Promise.race([hold.held,delay(30_000).then(()=>{throw Error('revision query not reached');})]);
    await delay(2_100);
    const received=async(socket,id)=>{const end=performance.now()+1_500;for(;;){const frame=await socket.next(end-performance.now());if(event(frame)?.Payload?.Id===id)return;}};
    let start=performance.now();const fromB=expectStatus(await e.write('B'),200);await received(a,fromB.id);const bToA=performance.now()-start;
    start=performance.now();const fromA=expectStatus(await e.write('A'),200);await received(b,fromA.id);const aToB=performance.now()-start;
    const previous=await e.pid('A','listen');const losses=lab.server('A').log.split(lost).length;
    await lab.db.sql(`SELECT pg_terminate_backend(${previous})`);
    await until('listener loss remains observable',()=>lab.server('A').log.split(lost).length>losses,3_000);
    await until('listener resubscribes independently',async()=>{const pid=await e.pid('A','listen');return pid&&pid!==previous;},5_000);
    const stopping=performance.now();const outcome=await lab.replicaFault('A','stop');const shutdownMs=performance.now()-stopping;
    assert.deepEqual(outcome,{exitCode:0,signal:null},'SIGTERM must be graceful, never the harness SIGKILL');
    assert.ok(shutdownMs<5_000,'shutdown does not wait for the held read');
    lab.proxies.A.clear();lab.event('bus05-held-read',{bToA,aToB,shutdownMs,callerDeadlineMs:2_000,graceful:true});
    await e.finish();
});
test('BUS-05 one failed periodic query produces no blanket refresh',{timeout:60_000},async(t)=>{
    const e=await setup(t,'bus05-read-failure');const a=await e.sockets('A',t);
    const fault=e.lab.proxies.A.interrupt('fail',/^SELECT uuid, \(extract\(epoch FROM updated_at\)/);
    await e.until('the real comparison query fails',()=>fault.fired,30_000);
    await noRecovery(a,5_000);e.lab.proxies.A.clear();
    e.lab.event('bus05-failed-read',{failedQueries:1,recoveryFrames:0});await e.finish();
});
test('BUS-05 response coverage excludes errors and a cancelled origin',{timeout:100_000},async(t)=>{
    const e=await setup(t,'bus05-response-coverage');const {lab}=e;
    const user=expectStatus(await lab.call('A','GET','/api/accounts/profile',e.auth),200).id;
    const [a,b]=await Promise.all([e.sockets('A',t),e.sockets('B',t)]);
    const probe=async(status)=>{const prior=expectStatus(await lab.call('B','GET','/api/accounts/revision-date',e.auth),200);
        return lab.call('A','POST',`/notifications/__bus05/coverage/${user}?status=${status}`,{},
            {ledger:e.ledger,effect:{object:`revision-${user}`,kind:'revision',user,minimum:prior+1,expectedRejection:status===500}});};
    expectStatus(await probe(200),200);await compareNow(lab);await Promise.all([noRecovery(a,4_000),noRecovery(b,4_000)]);
    expectStatus(await probe(500),500);await compareNow(lab);await Promise.all([e.nextRefresh(a,10_000),e.nextRefresh(b,10_000)]);
    const hold=lab.proxies.A.interrupt('hold-after',/^COMMIT$/);const pending=probe(200);await reached(hold);
    await lab.replicaFault('A','kill');lab.proxies.A.clear();assert.equal((await pending).outcome,'ambiguous-no-response');
    await e.nextRefresh(b,30_000);lab.event('bus05-response-coverage',{successHints:0,errorHints:2,cancelledOriginHints:1});await e.finish();
});
test('BUS-05 never announces unapproved or consumed anonymous requests',{timeout:70_000},async(t)=>{
    const e=await setup(t,'bus05-approval-negative');const {lab,editor,Hub}=e;
    const requester=new e.Enrollment(lab.server('A')).device(editor.account,'approval-negative-requester');expectStatus(await requester.login(),200);
    const pending=expectStatus(await lab.call('A','POST','/api/auth-requests',{json:{email:editor.account.email,deviceIdentifier:requester.id,publicKey:'a2V5',accessCode:'negative-code'}},
        {ledger:e.ledger,effect:{kind:'request'},witness:({id})=>({id})}),200);
    const socket=await Hub.connect(t,`${lab.server('A').url}/notifications/anonymous-hub?token=${pending.id}`);
    const silent=async()=>{const trips=await lab.proxies.A.record(()=>noRecoveryOrApproval(socket,6_500));
        assert.ok(trips.some(({kind,sql,result})=>kind==='execute'&&/^SELECT uuid, user_uuid FROM auth_requests/.test(sql)&&result==='SELECT 0'),'negative filter was actually queried');};
    await silent();
    expectStatus(await lab.call('B','PUT',`/api/auth-requests/${pending.id}`,{...e.auth,json:{deviceIdentifier:editor.id,key:e.encrypted('approved'),masterPasswordHash:null,requestApproved:true}},
        {ledger:e.ledger,effect:{kind:'approval',id:pending.id}}),200);
    const frame=event(await socket.next(5_000));assert.equal(frame.Type,16);
    const consumed=new Ledger(join(lab.evidence,'consumed.ndjson'));
    await consumed.attempt('operator',{kind:'consumed',id:pending.id},async()=>({status:200,body:await lab.db.sql(`UPDATE auth_requests SET authentication_date=clock_timestamp() WHERE uuid=${sqlLiteral(pending.id)}`)}));
    consumed.seal(1);
    await delay(2_100);while(socket.hasPendingFrame)await socket.next();await silent();
    const consumedReport=await reconcile(consumed.path,async()=>(await lab.db.sql(`SELECT authentication_date IS NOT NULL FROM auth_requests WHERE uuid=${sqlLiteral(pending.id)}`))==='t'?'present':'absent');
    lab.event('bus05-consumed-ledger',consumedReport);
    lab.event('bus05-approval-negative',{unapprovedHints:0,consumedHints:0,approvedPositiveControl:true});await e.finish();
});
async function noRecoveryOrApproval(socket,duration) {
    const end=performance.now()+duration;
    while(performance.now()<end){try{const frame=await socket.next(end-performance.now());assert.ok(![16,17].includes(event(frame)?.Type),'unapproved/consumed requests must not be announced');}
        catch(error){if(error.message==='Timed out waiting until the hub sends a message')break;throw error;}}
}

test('BUS-05 unchanged-date item hints preserve healthy standalone parity and recover a lost publication',{timeout:100_000},async(t)=>{
    const e=await setup(t,'bus05-legacy-parity');const {lab}=e;
    const user=expectStatus(await lab.call('A','GET','/api/accounts/profile',e.auth),200).id;
    const change=async(method,path,json)=>{
        const prior=expectStatus(await lab.call('A','GET','/api/accounts/revision-date',e.auth),200);
        return expectStatus(await lab.call('A',method,path,{...e.auth,json},
            {ledger:e.ledger,effect:{kind:'revision',user,minimum:prior+1}}),200);
    };
    const folder=await change('POST','/api/folders',{name:e.encrypted('legacy folder')});
    const cipher=expectStatus(await e.write('A'),200);
    await delay(150);
    const socket=await e.sockets('B',t);
    await noRecovery(socket,500);
    const ordinary=async(method,path,json)=>{
        const result=await change(method,path,json);
        const update=event(await socket.next());assert.equal(update.Type,0);assert.equal(update.Payload.Id,cipher.id);
        assert.equal(update.Payload.RevisionDate,cipher.revisionDate,'ordinary bytes retain the unchanged cipher date');
        await compareNow(lab);await noRecovery(socket,3_500);return result;
    };
    await ordinary('POST','/api/ciphers/move',{ids:[cipher.id],folderId:folder.id});
    await ordinary('PUT',`/api/ciphers/${cipher.id}/archive`);
    await ordinary('PUT',`/api/ciphers/${cipher.id}/unarchive`);
    const attachment=await ordinary('POST',`/api/ciphers/${cipher.id}/attachment/v2`,{
        fileName:e.encrypted('file'),fileSize:3,key:e.encrypted('attachment key'),adminRequest:false,
    });
    await ordinary('DELETE',`/api/ciphers/${cipher.id}/attachment/${attachment.attachmentId}`);
    const before=lab.server('A').log.split('notification publication failed; refresh pending').length;
    await e.withStalledNotify(async()=>{
        await change('POST','/api/ciphers/move',{ids:[cipher.id],folderId:null});
        await e.until('the unchanged-date publication is lost',()=>
            lab.server('A').log.split('notification publication failed; refresh pending').length>before,6_000);
    });
    await e.nextRefresh(socket,15_000);
    const sync=expectStatus(await lab.call('B','GET','/api/sync',e.auth),200);
    assert.equal(sync.ciphers.find(({id})=>id===cipher.id).folderId,null);
    await noRecovery(socket,3_500);
    lab.event('bus05-legacy-parity',{healthyOperations:5,healthyRecoveryFrames:0,lostPublicationHints:1,ordinaryDatesUnchanged:true});
    await e.finish();
});
