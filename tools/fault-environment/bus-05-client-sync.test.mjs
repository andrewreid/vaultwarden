// L1 characterisation uses the pinned client's method bodies with injected platform/API dependencies.
import assert from 'node:assert/strict';
import { stripTypeScriptTypes } from 'node:module';
import vm from 'node:vm';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

const sourceUrl = 'https://raw.githubusercontent.com/bitwarden/clients/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/sync/default-sync.service.ts';
const source = await (await fetch(sourceUrl, {signal:AbortSignal.timeout(15_000)})).text();
const names = ['override async fullSync(', 'private getInFlightApiCalls(', 'private async fetchSyncResponse(', 'private async needsSyncing('];
const methods = names.map((name) => {
    const start = source.indexOf('  '+name);
    assert.ok(start >= 0,name);
    const end = source.indexOf('\n  }',start)+4;
    assert.ok(end > start,name);
    return source.slice(start,end);
}).join('\n');
const Sync = vm.runInNewContext(stripTypeScriptTypes(`class Sync extends Object { ${methods} }; Sync`,{mode:'strip'}), {
    firstValueFrom:async (value) => value, map:(fn) => fn, AuthenticationStatus:{LoggedOut:0},
    PERF_TRACK_GROUP:'',PERF_TRACK:'',Date,
});
function fixture() {
    let completeOldSync;
    let requested=0;
    const revision=Date.now()-10_000;
    let serverRevision=revision-1_000;
    let ciphers=[];
    const calls=[];
    const client=new Sync();
    Object.assign(client,{
        inFlightApiCalls:new Map(),lastSync:new Date(revision-2_000),cache:[],
        accountService:{activeAccount$:{pipe:()=>'user'}},authService:{authStatusFor$:()=>1},
        logService:{startMeasurement:()=>({finish(){}}),debug:(...a)=>calls.push(a.join(' '))},
        apiService:{getAccountRevisionDate:async()=>serverRevision,refreshIdentityToken:async()=>{},
            getSync:()=>{requested++;const snapshot={profile:{id:'user'},ciphers:[...ciphers]};
                return requested===1 ? new Promise((resolve)=>{completeOldSync=()=>resolve(snapshot);}) : Promise.resolve(snapshot);}},
        syncStarted(){},syncCompleted(ok){return ok;},lastSync$(){return this.lastSync;},
        async setLastSync(date){this.lastSync=date;},async runCryptoSyncHandler(){},async syncProfile(){},async syncFolders(){},
        async syncCollections(){},async syncCiphers(value){this.cache=value;},async syncSends(){},
        async retryPendingSendDeletions(){},async syncSettings(){},async syncPolicies(){},
    });
    return {client,revision,calls,requested:()=>requested,ready:()=>Boolean(completeOldSync),
        release:()=>completeOldSync(),commit:()=>{serverRevision=revision;ciphers=[{id:'committed'}];}};
}
async function until(predicate) {
    const deadline=performance.now()+5_000;
    while(!predicate()) {assert.ok(performance.now()<deadline,'fixture deadline');await delay(1);}
}

test('BUS-05 L1: pre-commit response outstanding beyond grace remains a documented limit',{timeout:10_000},async()=>{
    const f=fixture();const original=f.client.fullSync(false);await until(f.ready);f.commit();
    await delay(2_050);
    const forced=f.client.fullSync(true);await until(()=>f.calls.length>0);f.release();await Promise.all([original,forced]);
    assert.equal(f.requested(),1,'the pinned client reused the stale request even for a forcing frame');
    assert.deepEqual(f.client.cache,[]);
    assert.ok(f.client.lastSync.getTime()>f.revision);
    assert.equal(await f.client.needsSyncing(false,'user'),false);
});
test('BUS-05 L1: finishing the stale response inside grace permits a fresh forced sync',{timeout:10_000},async()=>{
    const f=fixture();const original=f.client.fullSync(false);await until(f.ready);f.commit();
    await delay(100);f.release();await original;await delay(1_950);
    assert.equal(await f.client.fullSync(true),true);
    assert.equal(f.requested(),2);
    assert.deepEqual(f.client.cache,[{id:'committed'}]);
    assert.equal(f.calls.length,0);
});
