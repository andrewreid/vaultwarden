// Run alone after stopping this task's builds. Short open-loop refresh+/sync capacity samples.
import assert from 'node:assert/strict';
import {createPrivateKey,randomUUID,sign} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {join} from 'node:path';
import {loadavg,availableParallelism,freemem} from 'node:os';
import {execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {monitorEventLoopDelay} from 'node:perf_hooks';
import test from 'node:test';
import {setTimeout as delay} from 'node:timers/promises';
import {expectStatus,sqlLiteral,startBusLab} from './bus-lab.mjs';
import {Ledger,reconcile} from './ledger.mjs';
const pools=(process.env.VW_BUS05_POOLS??'4,10').split(',').map(Number);
const exec=promisify(execFile);
const processSeconds=async(pid)=>{const {stdout}=await exec('ps',['-p',String(pid),'-o','time=']);
    return stdout.trim().split(':').reduce((seconds,part)=>seconds*60+Number(part),0);};
const summary=(values)=>{values.sort((a,b)=>a-b);return {count:values.length,mean:values.reduce((sum,n)=>sum+n,0)/values.length,
    p50:values[Math.floor(values.length*.5)],p99:values[Math.ceil(values.length*.99)-1],max:values.at(-1)};};
for(const pool of pools)test(`BUS-05 forced refresh plus sync capacity at pool ${pool}`,{timeout:240_000},async(t)=>{
    const {lab,client}=await startBusLab(t,`bus05-capacity-${pool}`,{JOB_POLL_INTERVAL_MS:'0',DATABASE_MAX_CONNS:String(pool),VW_BUS05_CAPACITY:'1'},
        {postgresPair:true,entrypoint:'api::notifications::postgres::tests::postgres_bus_recovery_lab_replica'});
    const {Recorder,signUp,encrypted}=client;
    const setup=lab.ledger('capacity-http');
    class Recorded extends Recorder{
        call(actor,method,path,opts){return lab.call('A',method,path,opts,{ledger:setup,effect:{kind:path,email:opts.json?.email,device:opts.form?.deviceIdentifier},witness:({id})=>({id})});}
    }
    const owner=await signUp(new Recorded(lab.server('A')),'capacity-seed');
    const seed=await owner.ok('POST','/api/ciphers',{type:2,name:encrypted('capacity'),secureNote:{type:0}});
    const claims=JSON.parse(Buffer.from(owner.token.split('.')[1],'base64url'));
    const refresh=JSON.parse(Buffer.from(owner.refreshToken.split('.')[1],'base64url'));
    const fixture=new Ledger(join(lab.evidence,'capacity-fixture.ndjson'));
    const prefix=`capacity-${randomUUID()}-`,count=512;
    const cloned=await fixture.attempt('operator',{kind:'users',prefix},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO users SELECT (jsonb_populate_record(NULL::users,to_jsonb(u)||jsonb_build_object('uuid',gen_random_uuid()::text,
        'email',${sqlLiteral(prefix)}||n||'@baseline.example'))).* FROM users u CROSS JOIN generate_series(1,${count}) n
        WHERE u.uuid=${sqlLiteral(claims.sub)} RETURNING uuid`)}));
    const ids=cloned.body.split('\n');assert.equal(ids.length,count);
    await fixture.attempt('operator',{kind:'devices',prefix},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO devices SELECT (jsonb_populate_record(NULL::devices,to_jsonb(d)||jsonb_build_object('uuid',u.uuid,'user_uuid',u.uuid,
        'refresh_token',u.uuid,'push_token',null,'push_uuid',null))).* FROM devices d CROSS JOIN users u
        WHERE d.uuid=${sqlLiteral(claims.device)} AND u.email LIKE ${sqlLiteral(prefix+'%')}`)}));
    await fixture.attempt('operator',{kind:'ciphers',prefix},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO ciphers SELECT (jsonb_populate_record(NULL::ciphers,to_jsonb(c)||jsonb_build_object('uuid',gen_random_uuid()::text,
        'user_uuid',u.uuid))).* FROM ciphers c CROSS JOIN users u WHERE c.uuid=${sqlLiteral(seed.id)} AND u.email LIKE ${sqlLiteral(prefix+'%')}`)}));
    fixture.seal(3);
    const key=createPrivateKey(readFileSync(join(lab.data,'rsa_key.pem')));
    const tokens=ids.map((device_token)=>{const body=`${owner.refreshToken.split('.')[0]}.${Buffer.from(JSON.stringify({...refresh,device_token})).toString('base64url')}`;
        return `${body}.${sign('RSA-SHA256',Buffer.from(body),key).toString('base64url')}`;});
    const requests=lab.ledger('capacity-refresh',{worker:true});
    let cursor=0;
    const pair=async()=>{
        const started=performance.now();
        const index=cursor++%tokens.length,minimum=Date.now();
        const token=await lab.call('A','POST','/identity/connect/token',{
            form:{grant_type:'refresh_token',client_id:'web',refresh_token:tokens[index]},
        },{ledger:requests,effect:{kind:'device-use',id:ids[index],minimum}});
        if(token.status!==200)return {status:token.status,elapsedMs:performance.now()-started,stage:'refresh'};
        const sync=await lab.call('A','GET','/api/sync',{token:token.body.access_token});
        return {status:sync.status,elapsedMs:performance.now()-started,stage:'sync'};
    };
    for(let n=0;n<20;n++)assert.equal((await pair()).status,200);
    const rates=process.env.VW_BUS05_RATES?process.env.VW_BUS05_RATES.split(',').map(Number):
        [...new Set([1,2,4,8,16,32].map((factor)=>Math.min(200,pool*factor)))];
    for(const rate of rates){
        const appCpuBefore=await processSeconds(lab.server('A').pid),nodeCpuBefore=process.cpuUsage();
        const ledgerBefore=requests.diagnostics();
        const eventLoop=monitorEventLoopDelay({resolution:10});eventLoop.enable();
        const utilizationBefore=performance.eventLoopUtilization();
        const seconds=Number(process.env.VW_BUS05_SECONDS??8),start=performance.now(),pending=[],loadBefore=loadavg();let maxOfferLagMs=0;
        let sampling=true;const databaseCpu=[];
        const cpuSampling=(async()=>{while(sampling){
            const {stdout}=await exec('/opt/homebrew/bin/container',['stats','--no-stream',lab.db.project],{timeout:8_000});
            const row=stdout.trim().split('\n')[1];
            databaseCpu.push({elapsedMs:performance.now()-start,percent:Number(row.trim().split(/\s+/)[1].replace('%',''))});
            if(sampling)await delay(250);
        }})();
        const beforeLog=lab.server('A').log.length;
        const trips=await lab.proxies.A.record(async()=>{
            for(let n=0;n<rate*seconds;n++){
                const due=start+n*1_000/rate;await delay(Math.max(0,due-performance.now()));
                maxOfferLagMs=Math.max(maxOfferLagMs,performance.now()-due);pending.push(pair());
            }
            await Promise.all(pending);
        });
        const results=await Promise.all(pending),latencies=results.map(({elapsedMs})=>elapsedMs).sort((a,b)=>a-b);
        const elapsedMs=performance.now()-start,nodeCpu=process.cpuUsage(nodeCpuBefore),appCpuAfter=await processSeconds(lab.server('A').pid);
        const eventLoopUtilization=performance.eventLoopUtilization(utilizationBefore).utilization;
        eventLoop.disable();sampling=false;await cpuSampling;
        const ledgerAfter=requests.diagnostics(),ledgerActive=ledgerAfter.eventLoop.active-ledgerBefore.eventLoop.active,
            ledgerIdle=ledgerAfter.eventLoop.idle-ledgerBefore.eventLoop.idle;
        const statuses=Object.fromEntries([...new Set(results.map(({status})=>status))].map((s)=>[s,results.filter(({status})=>status===s).length]));
        const failures=Object.fromEntries([...lab.server('A').log.slice(beforeLog).matchAll(/BUS05 capacity checkout_failure=([\w-]+)/g)]
            .map(([,stage])=>[stage,0]));
        for(const [,stage]of lab.server('A').log.slice(beforeLog).matchAll(/BUS05 capacity checkout_failure=([\w-]+)/g))failures[stage]++;
        const sqlStates=Object.fromEntries([...new Set(trips.map(({sqlState})=>sqlState).filter(Boolean))]
            .map((s)=>[s,trips.filter(({sqlState})=>sqlState===s).length]));
        const waits=[...lab.server('A').log.slice(beforeLog).matchAll(/BUS05 capacity checkout_us=(\d+) semaphore_us=(\d+)/g)];
        const checkoutMs=summary(waits.map(([,total])=>Number(total)/1_000));
        const semaphoreMs=summary(waits.map(([,total,permit])=>Number(permit)/1_000));
        const statementsMs=summary(trips.filter(({kind,sql,elapsedMs})=>kind==='execute'&&Number.isFinite(elapsedMs)&&!sql.includes('pg_catalog.pg_is_in_recovery'))
            .map(({elapsedMs})=>elapsedMs));
        const validationMs=summary(trips.filter(({sql,elapsedMs})=>sql?.includes('pg_catalog.pg_is_in_recovery')&&Number.isFinite(elapsedMs)).map(({elapsedMs})=>elapsedMs));
        const sample={pool,offeredPairsPerSecond:rate,sampleSeconds:seconds,pairs:results.length,successfulPairs:statuses[200]??0,
            successfulPairsPerSecond:(statuses[200]??0)/(elapsedMs/1_000),
            p99Ms:latencies[Math.ceil(latencies.length*.99)-1],maxMs:latencies.at(-1),maxOfferLagMs,statuses,checkoutFailures:failures,sqlStates,
            cpu:{database:databaseCpu,applicationPercent:(appCpuAfter-appCpuBefore)*100_000/elapsedMs,
                generatorPercent:(nodeCpu.user+nodeCpu.system)/elapsedMs/10},
            eventLoop:{utilization:eventLoopUtilization,p99Ms:eventLoop.percentile(99)/1e6,maxMs:eventLoop.max/1e6},
            journal:{eventLoopUtilization:ledgerActive/(ledgerActive+ledgerIdle),beforeHttpDelayMs:summary(ledgerAfter.sendDelaysMs)},
            checkoutMs,semaphoreMs,statementsMs,validationMs,
            host:{loadBefore,loadAfter:loadavg(),cpus:availableParallelism(),freeMemoryBytes:freemem()}};
        sample.backlogged=sample.p99Ms>1_000||sample.successfulPairsPerSecond<rate*.95||sample.journal.beforeHttpDelayMs.p99>250;
        lab.event('bus05-capacity',sample);t.diagnostic(JSON.stringify(sample));
        await delay(2_000);
        if(results.some(({status})=>status!==200)||sample.backlogged)break;
    }
    await lab.seal(requests);await lab.seal(setup);
    const revisions=new Map((await lab.db.sql(`SELECT uuid||'|'||floor(extract(epoch FROM updated_at)*1000)::bigint
        FROM devices WHERE user_uuid IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')})`))
        .split('\n').map((row)=>{const [id,time]=row.split('|');return [id,Number(time)];}));
    const report=await reconcile(requests.path,async({id,minimum})=>(revisions.get(id)??0)>=minimum?'present':'absent');
    lab.event('bus05-capacity-ledger',report);
    const fixtureReport=await reconcile(fixture.path,async({kind})=>{
        const where=kind==='users'?`email LIKE ${sqlLiteral(prefix+'%')}`:`user_uuid IN (SELECT uuid FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')})`;
        return Number(await lab.db.sql(`SELECT count(*) FROM ${kind} WHERE ${where}`))===count?'present':'absent';
    });
    lab.event('bus05-capacity-fixture',fixtureReport);
});
