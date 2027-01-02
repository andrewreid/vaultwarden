import assert from 'node:assert/strict';
import test from 'node:test';
import {clientOutcome} from './bus-05-wave-diagnostics.mjs';
test('wave diagnostics distinguish HTTP refusal, successful sync and transport timeout without payloads',async()=>{
    const rows=[];
    await clientOutcome(rows,'synthetic','refresh',async()=>({status:503,body:{secret:'discard'}}));
    await clientOutcome(rows,'synthetic','sync',async()=>({status:200,body:{secret:'discard'}}));
    await assert.rejects(clientOutcome(rows,'synthetic','sync',async()=>{throw new DOMException('private detail','TimeoutError');}));
    assert.deepEqual(rows.map(({stage,status,error})=>({stage,status,error})),[
        {stage:'refresh',status:503,error:null},{stage:'sync',status:200,error:null},{stage:'sync',status:null,error:'TimeoutError'}]);
    assert.ok(rows.every(r=>Number.isFinite(r.durationMs)&&r.utc));
    assert.ok(!JSON.stringify(rows).includes('discard')&&!JSON.stringify(rows).includes('private detail'));
});
