import assert from 'node:assert/strict';
import {createPrivateKey,randomUUID,sign} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {join} from 'node:path';
import test from 'node:test';
import {setTimeout as delay} from 'node:timers/promises';
import {event,expectStatus,sqlLiteral,startBusLab} from './bus-lab.mjs';
import {Ledger,reconcile} from './ledger.mjs';

test('BUS-05 a 500-member audience receives ordinary frames and recovers publisher overflow',{timeout:180_000},async(t)=>{
    const {lab,client,withStalledNotify}=await startBusLab(t,'bus05-audience',{JOB_POLL_INTERVAL_MS:'0',DATABASE_MAX_CONNS:'4'},
        {postgresPair:true,entrypoint:'api::notifications::postgres::tests::postgres_bus_recovery_lab_replica'});
    const {Recorder,signUp,Hub,encrypted,until}=client;
    const ledger=lab.ledger('audience-http');
    class Recorded extends Recorder{
        call(actor,method,path,opts){return lab.call('A',method,path,opts,{ledger,effect:{kind:path,email:opts.json?.email},witness:({id})=>({id})});}
    }
    const owner=await signUp(new Recorded(lab.server('A')),'audience-owner');
    const org=await owner.ok('POST','/api/organizations',{name:'500 members',billingEmail:owner.account.email,
        collectionName:encrypted('collection'),key:encrypted('organization key'),planType:0});
    const collection=(await owner.ok('GET',`/api/organizations/${org.id}/collections`)).data[0];
    const claims=JSON.parse(Buffer.from(owner.token.split('.')[1],'base64url'));
    const fixture=new Ledger(join(lab.evidence,'audience-fixture.ndjson'));
    const prefix=`audience-${randomUUID()}-`;
    const cloned=await fixture.attempt('operator',{kind:'users',prefix},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO users SELECT (jsonb_populate_record(NULL::users,to_jsonb(u)||jsonb_build_object('uuid',gen_random_uuid()::text,
        'email',${sqlLiteral(prefix)}||n||'@baseline.example'))).* FROM users u CROSS JOIN generate_series(1,499) n
        WHERE u.uuid=${sqlLiteral(claims.sub)} RETURNING uuid`)}));
    const ids=cloned.body.split('\n');assert.equal(ids.length,499);
    await fixture.attempt('operator',{kind:'memberships',prefix},async()=>({status:200,body:await lab.db.sql(`
        INSERT INTO users_organizations SELECT (jsonb_populate_record(NULL::users_organizations,to_jsonb(m)||jsonb_build_object(
        'uuid',gen_random_uuid()::text,'user_uuid',u.uuid,'atype',2,'access_all',true))).*
        FROM users_organizations m CROSS JOIN users u WHERE m.org_uuid=${sqlLiteral(org.id)}
        AND m.user_uuid=${sqlLiteral(claims.sub)} AND u.email LIKE ${sqlLiteral(prefix+'%')}`)}));
    fixture.seal(2);
    const key=createPrivateKey(readFileSync(join(lab.data,'rsa_key.pem')));
    const mint=(sub)=>{const body=`${owner.token.split('.')[0]}.${Buffer.from(JSON.stringify({...claims,sub,device:sub})).toString('base64url')}`;
        return `${body}.${sign('RSA-SHA256',Buffer.from(body),key).toString('base64url')}`;};
    const audience=[claims.sub,...ids],sockets=[];let next=0;
    await Promise.all(Array.from({length:20},async()=>{while(next<audience.length){const sub=audience[next++];
        sockets.push({sub,hub:await Hub.connect(t,`${lab.server('B').url}/notifications/hub?access_token=${mint(sub)}`)});}}));
    const note=(name)=>({type:2,organizationId:org.id,name:encrypted(name),secureNote:{type:0}});
    let item;
    const trips=await lab.proxies.A.record(async()=>{
        item=await owner.ok('POST','/api/ciphers/create',{cipher:note('ordinary500'),collectionIds:[collection.id]});
        await Promise.all(sockets.map(async({hub})=>{const update=event(await hub.next());assert.equal(update.Type,1);assert.equal(update.Payload.Id,item.id);}));
    });
    const notifications=trips.filter(({sql})=>/^SELECT pg_catalog.pg_notify/.test(sql));
    assert.equal(notifications.length,5,'five 100-member NOTIFY chunks, no audience fallback');
    await lab.db.sql(`SELECT pg_notify('vaultwarden_bus',${sqlLiteral(JSON.stringify([2,randomUUID(),randomUUID(),{k:'g'}]))})`);
    await delay(3_500);
    assert.ok(sockets.every(({hub})=>!hub.hasPendingFrame),'every ordinary frame covered its recipient; no recovery');
    const before=lab.server('A').log.match(/notification publication failed; refresh pending/g)?.length??0;
    let slowest=0;
    await withStalledNotify(async()=>{
        // Each edit needs five chunks. 20 edits exceed the publisher's 64-entry queue.
        for(let n=0;n<20;n++){const start=performance.now();await owner.ok('PUT',`/api/ciphers/${item.id}`,note(`overflow-${n}`));
            slowest=Math.max(slowest,performance.now()-start);}
        await until('publisher failure is observed',()=>((lab.server('A').log.match(/notification publication failed; refresh pending/g)?.length??0)>before),8_000);
    });
    let hints=0,ordinary=0;const start=performance.now();
    await Promise.all(sockets.map(async({sub,hub})=>{for(;;){const update=event(await hub.next(60_000-(performance.now()-start)));
        if(update.Type===17){assert.equal(update.Payload.UserId,sub);hints++;break;}
        assert.equal(update.Payload.Id,item.id);ordinary++;}}));
    await delay(3_500);
    for(const {hub} of sockets)while(hub.hasPendingFrame)assert.notEqual(event(await hub.next())?.Type,17,'no repeated recovery');
    assert.equal(hints,500);
    assert.ok(slowest<1_500,`writes stay independent of transport: ${slowest}ms`);
    lab.event('bus05-audience',{members:500,ordinaryChunks:notifications.length,healthyRecoveryFrames:0,overflowEdits:20,
        overflowOrdinaryFrames:ordinary,recoveryFrames:hints,recoveryMs:performance.now()-start,slowestWriteMs:slowest});
    lab.seal(ledger);
    const report=await reconcile(ledger.path,async(effect,witness)=>{
        if(effect.kind.includes('register/finish'))return (await lab.db.sql(`SELECT count(*) FROM users WHERE email=${sqlLiteral(effect.email)}`))==='1'?'present':'absent';
        if(effect.kind==='/identity/connect/token')return 'present';
        const table=effect.kind==='/api/organizations'?'organizations':'ciphers';
        return (await lab.db.sql(`SELECT count(*) FROM ${table} WHERE uuid=${sqlLiteral(witness?.id??item.id)}`))==='1'?'present':'absent';
    });
    assert.ok(report.results.every(({classification})=>classification!=='acknowledged-and-LOST'));
    const fixtureReport=await reconcile(fixture.path,async({kind})=>(await lab.db.sql(kind==='users'?
        `SELECT count(*) FROM users WHERE email LIKE ${sqlLiteral(prefix+'%')}`:
        `SELECT count(*) FROM users_organizations WHERE org_uuid=${sqlLiteral(org.id)} AND user_uuid<>${sqlLiteral(claims.sub)}`))==='499'?'present':'absent');
    lab.event('bus05-audience-ledgers',{http:report,fixture:fixtureReport});
});
