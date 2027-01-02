import assert from 'node:assert/strict';
import {mkdtempSync,readFileSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import test from 'node:test';
import {WorkerLedger} from './worker-ledger.mjs';
import {reconcile} from './ledger.mjs';

test('worker ledger persists intent before sending and preserves concurrent outcomes without response bodies',async(t)=>{
    const folder=mkdtempSync(join(tmpdir(),'bus05-worker-ledger-')),path=join(folder,'ledger.ndjson');
    const ledger=new WorkerLedger(path);
    t.after(async()=>{await ledger.close();rmSync(folder,{recursive:true,force:true});});
    const stored=new Set();
    await Promise.all(Array.from({length:50},async(_,marker)=>{
        const result=await ledger.attempt('A',{marker},async()=>{
            const records=readFileSync(path,'utf8').trim().split('\n').map(JSON.parse);
            assert.ok(records.some((record)=>record.event==='attempt'&&record.effect.marker===marker),'intent is durable before HTTP');
            stored.add(marker);return {status:200,body:{marker,token:'never journal this'}};
        },({marker})=>({marker}));
        assert.equal(result.status,200);assert.equal(result.body.marker,marker);
    }));
    const rejected=await ledger.attempt('B',{marker:'rejected',expectedRejection:true},async()=>({status:400,body:{token:'never journal this'}}));
    assert.equal(rejected.outcome,'rejected');
    const ambiguous=await ledger.attempt('B',{marker:'ambiguous'},async()=>{throw new TypeError('fetch failed');});
    assert.equal(ambiguous.outcome,'ambiguous-no-response');
    await ledger.seal(52);
    assert.ok(!readFileSync(path,'utf8').includes('never journal this'));
    const report=await reconcile(path,async({marker})=>stored.has(marker)?'present':'absent');
    assert.equal(report.results.length,52);
    assert.equal(report.results.filter(({classification})=>classification==='acknowledged-and-LOST').length,0);
    assert.equal(ledger.diagnostics().sendDelaysMs.length,52);
});
