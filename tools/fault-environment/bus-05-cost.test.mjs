// Real HTTP writes and open account sockets, followed by a fleet-sized lost-update drill.
import assert from 'node:assert/strict';
import { createPrivateKey, randomUUID, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { event, expectStatus, sqlLiteral, startBusLab } from './bus-lab.mjs';
import { Ledger, reconcile } from './ledger.mjs';
import {measureWave,clientOutcome} from './bus-05-wave-diagnostics.mjs';
const profile=process.env.VW_BUS05_PROFILE??'opt0';
const options={postgresPair:true,entrypoint:'api::notifications::postgres::tests::postgres_bus_recovery_lab_replica'};
const pool=Number(process.env.VW_BUS05_POOL??10);

// Quiet-host acceptance stays strict. CI's out-of-target fleet gates sustained stalls, not one tail sample.
function assertOutsideLatency({count,ci,maxMs,phaseLatencies}) {
    if(ci && count===5_000) {
        for(const [phase,{requests,p99Ms}] of Object.entries(phaseLatencies))if(requests)
            assert.ok(Number.isFinite(p99Ms)&&p99Ms<5_000,`${phase} outside workload p99 must stay below the CI 5s stall guard: ${p99Ms}ms`);
    } else assert.ok(maxMs<1_500,`outside login/edit latency stays below the reference-lab 1.5s guard: ${maxMs}ms`);
}

const baselineQuery=({kind,sql,result})=>kind==='execute' && /SELECT .*"users"\."uuid".*"users"\."updated_at"/s.test(sql) && /^SELECT \d+$/.test(result??'');
const revisionQuery=({kind,sql,result})=>kind==='execute' && /^SELECT uuid, \(extract\(epoch FROM updated_at\)/.test(sql) && /^SELECT \d+$/.test(result??'');
for(const count of [1_500,5_000]) {
 test(`BUS-05 changing-account and fleet convergence cost ${profile} at ${count} sockets, pool ${pool}`,{timeout:720_000},async(t)=>{
    const {lab,client}=await startBusLab(t,`bus05-cost-${profile}-${count}-pool-${pool}`,{JOB_POLL_INTERVAL_MS:'0',DATABASE_MAX_CONNS:String(pool),VW_BUS05_CAPACITY:'1'},options);
    const {Recorder,signUp,Hub,encrypted}=client;
    const setup=lab.ledger('cost-setup',{worker:true});
    class Enrollment extends Recorder {
        call(actor,method,path,opts){return lab.call('A',method,path,opts,{ledger:setup,effect:path.includes('register/finish')?
            {kind:'user',email:opts.json.email}:{kind:'device',id:opts.form?.deviceIdentifier}});}
    }
    const editor=await signUp(new Enrollment(lab.server('A')),'cost-seed');
    const [header,payload]=editor.token.split('.');
    const original=JSON.parse(Buffer.from(payload,'base64url'));
    const [refreshHeader,refreshPayload]=editor.refreshToken.split('.');
    const originalRefresh=JSON.parse(Buffer.from(refreshPayload,'base64url'));
    const seed=expectStatus(await lab.call('A','POST','/api/ciphers',{token:editor.token,json:{type:2,name:encrypted('seed'),secureNote:{type:0}}},
        {ledger:setup,effect:{kind:'seed'}}),200);
    const prefix=`cost-${randomUUID()}-`;
    const cohortLedger=new Ledger(join(lab.evidence,'cohort.ndjson'));
    const cohort=await cohortLedger.attempt('operator',{kind:'cohort',prefix,count},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO users SELECT (jsonb_populate_record(NULL::users,to_jsonb(u)||jsonb_build_object('uuid',gen_random_uuid()::text,
            'email',${sqlLiteral(prefix)}||n||'@baseline.example'))).*
        FROM users u CROSS JOIN generate_series(1,${count}) n WHERE u.uuid=${sqlLiteral(original.sub)} RETURNING uuid`)}));
    const ids=cohort.body.split('\n');assert.equal(ids.length,count);
    await cohortLedger.attempt('operator',{kind:'devices',prefix,count},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO devices SELECT (jsonb_populate_record(NULL::devices,to_jsonb(d)||jsonb_build_object('uuid',u.uuid,'user_uuid',u.uuid,
            'refresh_token',u.uuid,'twofactor_remember',null,'push_token',null,'push_uuid',null))).*
        FROM users u CROSS JOIN devices d WHERE u.email LIKE ${sqlLiteral(prefix+'%')} AND d.uuid=${sqlLiteral(original.device)}
            AND d.user_uuid=${sqlLiteral(original.sub)}`)}));
    await cohortLedger.attempt('operator',{kind:'ciphers',prefix,count},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO ciphers SELECT (jsonb_populate_record(NULL::ciphers,to_jsonb(c)||jsonb_build_object('uuid',gen_random_uuid()::text,'user_uuid',u.uuid))).*
        FROM users u CROSS JOIN ciphers c WHERE u.email LIKE ${sqlLiteral(prefix+'%')} AND c.uuid=${sqlLiteral(seed.id)}`)}));
    cohortLedger.seal(3);
    const key=createPrivateKey(readFileSync(join(lab.data,'rsa_key.pem')));
    const mint=(claims,h=header)=>{const data=`${h}.${Buffer.from(JSON.stringify(claims)).toString('base64url')}`;
        return `${data}.${sign('RSA-SHA256',Buffer.from(data),key).toString('base64url')}`;};
    const sockets=[];let next=0;const connectedAt=performance.now();
    const connectionTrips=await lab.proxies.A.record(()=>Promise.all(Array.from({length:20},async()=>{
        while(next<ids.length){const sub=ids[next++];const token=mint({...original,sub,device:sub});
            sockets.push({sub,token,refreshToken:mint({...originalRefresh,device_token:sub},refreshHeader),
                hub:await Hub.connect(t,`${lab.server('A').url}/notifications/hub?access_token=${token}`)});}
    })));
    const connectedMs=performance.now()-connectedAt;assert.equal(sockets.length,count);
    const drain=async()=>{let recoveryFrames=0,ordinaryFrames=0;
        for(const {hub} of sockets)while(hub.hasPendingFrame){const type=event(await hub.next())?.Type;
            if(type===17)recoveryFrames++;else if(type!==undefined)ordinaryFrames++;}
        return {recoveryFrames,ordinaryFrames};};
    const idleStart=performance.now();const idleTrips=await lab.proxies.A.record(()=>delay(60_000));
    assert.equal((await drain()).recoveryFrames,0,'idle accounts have no recovery requests');
    const writes=lab.ledger('cost-changing',{worker:true});let written=0;const changingStart=performance.now();
    const changingTrips=await lab.proxies.A.record(async()=>{
        // At least four maximum-length periods, at FND-02's five writes/s; origins alternate.
        for(let n=0;n<480;n++){
            await delay(Math.max(0,changingStart+n*200-performance.now()));
            const socket=sockets[n%sockets.length];const marker=`${prefix}${n}`;
            expectStatus(await lab.call(n%2?'B':'A','POST','/api/ciphers',{token:socket.token,
                json:{type:2,name:encrypted(marker),secureNote:{type:0}}},
                {ledger:writes,effect:{kind:'cipher',marker},witness:({id})=>({id})}),200);written++;
        }
        await delay(Math.max(0,changingStart+96_000-performance.now()));
    });
    await lab.seal(writes);
    const healthy=await drain();assert.equal(healthy.recoveryFrames,0,'changing healthy accounts, including actors, receive no recovery');
    const queries=[...idleTrips,...changingTrips].filter(revisionQuery);
    assert.ok(queries.length>=Math.ceil(count/256)*6,'complete indexed comparison passes');
    assert.ok(queries.every(({result})=>Number(result.match(/\d+/)[0])<=256));
    assert.ok(connectionTrips.filter(baselineQuery).length>=count);
    lab.event('bus05-healthy-cost',{count,connectedMs,idleSeconds:(changingStart-idleStart)/1_000,changingSeconds:(performance.now()-changingStart)/1_000,
        writes:written,writeRate:written/((performance.now()-changingStart)/1_000),recoveryFrames:healthy.recoveryFrames,
        extraSyncs:0,extraRevisionRequests:0,ordinaryFrames:healthy.ordinaryFrames,revisionQueries:queries.length});
    const mutations=new Ledger(join(lab.evidence,'uncovered.ndjson'));
    // Commit immediately after the last batch's snapshot, then release its answer. The following pass must find this gap.
    const block=lab.proxies.A.interrupt('hold-after',/^SELECT uuid, \(extract\(epoch FROM updated_at\)/,{skip:Math.ceil(count/256)-1});
    await Promise.race([block.held,delay(30_000).then(()=>{throw Error('comparison boundary deadline');})]);
    const marker=encrypted(`recovered-${prefix}`);const fixed=new Date().toISOString();
    await mutations.attempt('operator',{kind:'uncovered',prefix,count,marker,fixed},async()=>({status:200,body:await lab.db.sql(`
        BEGIN; UPDATE ciphers SET name=${sqlLiteral(marker)},updated_at=${sqlLiteral(fixed)}::timestamp
        WHERE user_uuid IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')});
        UPDATE users SET updated_at=GREATEST(updated_at+interval '1 millisecond',${sqlLiteral(fixed)}::timestamp)
        WHERE email LIKE ${sqlLiteral(prefix+'%')}; COMMIT`)}));
    mutations.seal(1);const usable=performance.now();lab.proxies.A.clear();
    const rate=Number(lab.server('A').log.match(/BUS05 recovery_rate=(\d+)/)?.[1]);
    assert.ok(rate>0,'the actual paced adapter reports its lab dispatch budget');
    const budgetMs=Math.max(60_000,26_000+count/rate*1_000+30_000);
    const outside=lab.ledger('cost-ordinary',{worker:true});let stopOutside=false,firstHintAt;const ordinary=[];
    const outsideWork=(async()=>{let n=0;while(!stopOutside){const start=performance.now(),minimum=Date.now(),utc=new Date().toISOString();
        const login=await lab.call('A','POST','/identity/connect/token',{form:{grant_type:'password',username:editor.account.email,
            password:client.PASSWORD_HASH,scope:'api offline_access',client_id:'web',deviceType:'9',deviceIdentifier:editor.id,deviceName:'outside-wave'}},
            {ledger:outside,effect:{kind:'device',id:editor.id,minimum}});
        ordinary.push({utc,kind:'login',status:login.status,elapsedMs:performance.now()-start,phase:firstHintAt!==undefined&&start>=firstHintAt?'during':'before'});
        const editStart=performance.now(),editUtc=new Date().toISOString();
        const edited=await lab.call('A','PUT',`/api/ciphers/${seed.id}`,{token:editor.token,json:{type:2,name:encrypted(`outside-${n++}`),secureNote:{type:0}}},
            {ledger:outside,effect:{kind:'cipher',id:seed.id},witness:({revisionDate})=>({revisionDate})});
        ordinary.push({utc:editUtc,kind:'edit',status:edited.status,elapsedMs:performance.now()-editStart,phase:firstHintAt!==undefined&&editStart>=firstHintAt?'during':'before'});
        await delay(Math.max(0,start+1_000-performance.now()));
    }})();
    const outcomes=[];setup.diagnostics();
    const finishMeasurements=measureWave(lab,profile);
    let nextClient=0,hints=0;const completed=[];
    const wave=await Promise.allSettled(Array.from({length:count},async()=>{
        while(nextClient<sockets.length){const socket=sockets[nextClient++];const deadline=usable+budgetMs;let hint;
            while(!hint){const frame=await socket.hub.next(Math.max(1,deadline-performance.now()));if(event(frame)?.Type===17)hint=event(frame);}
            firstHintAt??=performance.now();hints++;assert.equal(hint.Payload.UserId,socket.sub);assert.equal(hint.ContextId,null);
            const token=expectStatus(await clientOutcome(outcomes,socket.sub,'refresh',()=>lab.call('A','POST','/identity/connect/token',{form:{grant_type:'refresh_token',client_id:'web',refresh_token:socket.refreshToken}},
                {ledger:setup,effect:{kind:'cohort-device',id:socket.sub}})),200);
            const sync=expectStatus(await clientOutcome(outcomes,socket.sub,'sync',()=>lab.call('A','GET','/api/sync',{token:token.access_token})),200);
            const verifiedRevision=sync.ciphers.some((c)=>c.name===marker&&Date.parse(c.revisionDate)===Date.parse(fixed));
            outcomes.findLast(r=>r.client===socket.sub&&r.stage==='sync').verifiedRevision=verifiedRevision;
            assert.ok(verifiedRevision,'client holds committed R');
            completed.push(performance.now()-usable);
        }
    }));
    stopOutside=true;await outsideWork;await lab.seal(outside);
    await finishMeasurements();
    lab.event('bus05-journal-diagnostics',{profile,setup:setup.diagnostics(),outside:outside.diagnostics()});
    for(const outcome of outcomes)lab.event('bus05-client-outcome',outcome);
    for(const outcome of ordinary)lab.event('bus05-ordinary-outcome',outcome);
    const outcomeCounts=Object.fromEntries(['refresh','sync'].map(stage=>[stage,outcomes.filter(r=>r.stage===stage)
        .reduce((counts,r)=>{const key=r.status??r.error??'no-response';counts[key]=(counts[key]??0)+1;return counts;},{})]));
    console.log('BUS05 client-outcomes '+JSON.stringify({profile,count,outcomeCounts}));
    const outsideTimes=ordinary.map(({elapsedMs})=>elapsedMs).sort((a,b)=>a-b);
    const outside503=ordinary.filter(({status})=>status===503).length;
    const phaseLatencies=Object.fromEntries(['before','during'].map((phase)=>{
        const times=ordinary.filter((entry)=>entry.phase===phase).map(({elapsedMs})=>elapsedMs).sort((a,b)=>a-b);
        return [phase,{requests:times.length,p99Ms:times[Math.ceil(times.length*.99)-1],maxMs:times.at(-1)}];
    }));
    const outsideMetrics={profile,count,pool,rate,hints,rejectedRefreshes:wave.filter(({status})=>status==='rejected').length,requests:ordinary.length,statuses:ordinary.reduce((counts,{status})=>({...counts,[status]:(counts[status]??0)+1}),{}),
        p99Ms:outsideTimes[Math.ceil(outsideTimes.length*.99)-1],maxMs:outsideTimes.at(-1),phaseLatencies};
    lab.event('bus05-outside-wave',outsideMetrics);
    // This numeric summary must survive even when an assertion fails or artifact upload is cancelled.
    console.log('BUS05 outside-wave '+JSON.stringify(outsideMetrics));
    assert.equal(outside503,0,'recovery leaves ordinary logins and cipher edits available');
    assert.ok(ordinary.every(({status})=>status===200));
    assert.ok(phaseLatencies.during.requests>=20,'ordinary workload overlaps recovery dispatch');
    assert.equal(wave.filter(({status})=>status==='rejected').length,0,'every independent client successfully refreshes and retrieves sync');
    assert.equal(hints,count);const lastMs=Math.max(...completed);
    assert.ok(lastMs<=budgetMs,`bounded paced convergence ${lastMs}ms`);
    await delay(3_000);assert.equal((await drain()).recoveryFrames,0,'exactly one hint per affected connection, no loop');
    lab.event('bus05-fleet-convergence',{count,pool,rate,hints,lastMs,marginMs:60_000-lastMs,n2Met:lastMs<=60_000,budgetMs,
        clientTokenRefreshes:count,clientSyncs:count,socketReconnects:0});
    await lab.seal(setup);
    const cohortReport=await reconcile(cohortLedger.path,async(effect)=>{
        const table=effect.kind==='devices'?'devices':effect.kind==='ciphers'?'ciphers':'users';
        const where=table==='users'?`email LIKE ${sqlLiteral(prefix+'%')}`:`${table==='devices'?'user_uuid':'user_uuid'} IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')})`;
        const rows=Number(await lab.db.sql(`SELECT count(*) FROM ${table} WHERE ${where}`));
        return rows>=count?'present':'partial';});
    const cipherIds=new Set((await lab.db.sql(`SELECT uuid FROM ciphers WHERE user_uuid IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')}) OR uuid=${sqlLiteral(seed.id)}`)).split('\n'));
    const deviceIds=new Set((await lab.db.sql(`SELECT uuid FROM devices WHERE user_uuid IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')}) OR uuid=${sqlLiteral(editor.id)}`)).split('\n'));
    const writesReport=await reconcile(writes.path,async(_,witness)=>cipherIds.has(witness.id)?'present':'absent');
    const mutationReport=await reconcile(mutations.path,async()=>(await lab.db.sql(`SELECT count(*) FROM ciphers WHERE name=${sqlLiteral(marker)}`))===String(count+written)?'present':'partial');
    const setupReport=await reconcile(setup.path,async(effect)=>{
        if(effect.kind==='user')return(await lab.db.sql(`SELECT count(*) FROM users WHERE email=${sqlLiteral(effect.email)}`))==='1'?'present':'absent';
        if(effect.kind==='seed')return cipherIds.has(seed.id)?'present':'absent';
        return deviceIds.has(effect.id)?'present':'absent';});
    lab.event('bus05-cost-ledgers',{cohort:cohortReport,writes:writesReport,mutations:mutationReport,setup:setupReport});
    const outsideRevision=Number(await lab.db.sql(`SELECT floor(extract(epoch FROM updated_at)*1000)::bigint FROM ciphers WHERE uuid=${sqlLiteral(seed.id)}`));
    const outsideDevice=Number(await lab.db.sql(`SELECT floor(extract(epoch FROM updated_at)*1000)::bigint FROM devices WHERE uuid=${sqlLiteral(editor.id)}`));
    const outsideReport=await reconcile(outside.path,async({kind,minimum},witness)=>
        kind==='device'?(outsideDevice>=minimum?'present':'absent'):(outsideRevision>=Date.parse(witness.revisionDate)?'present':'absent'));
    lab.event('bus05-outside-ledger',outsideReport);
    if(count===1_500)assert.ok(lastMs<=60_000,`N2 NOT MET at pool ${pool}: ${lastMs}ms`);
    assertOutsideLatency({...outsideMetrics,ci:process.env.CI==='true'});
    // The 5,000-socket result is a measured limit, not a claim to meet N2 at that fleet size.
 });
}


test('BUS-05 outside workload latency guard keeps target acceptance and rejects sustained CI stalls',()=>{
    const metrics={count:5_000,ci:true,maxMs:1_700,phaseLatencies:{
        before:{requests:30,p99Ms:80},during:{requests:200,p99Ms:100}}};
    assert.doesNotThrow(()=>assertOutsideLatency(metrics),'isolated CI tail does not fail the out-of-target fleet');
    assert.throws(()=>assertOutsideLatency({...metrics,count:1_500}),/reference-lab/,'target cohort retains max guard on CI');
    assert.throws(()=>assertOutsideLatency({...metrics,ci:false}),/reference-lab/,'quiet-host fleet retains max guard');
    for(const phase of ['before','during'])assert.throws(()=>assertOutsideLatency({...metrics,
        phaseLatencies:{...metrics.phaseLatencies,[phase]:{requests:100,p99Ms:5_000}}}),/CI 5s stall guard/,
        `${phase} sustained slowdown fails even when every request eventually returns 200`);
    assert.throws(()=>assertOutsideLatency({...metrics,phaseLatencies:{during:{requests:20,p99Ms:NaN}}}),/stall guard/);
    assert.doesNotThrow(()=>assertOutsideLatency({...metrics,count:1_500,maxMs:1_499}));
});
