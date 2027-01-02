import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { writeFileSync, readFileSync } from 'node:fs';
import { loadavg } from 'node:os';
import {setTimeout as delay} from 'node:timers/promises';
const exec=promisify(execFile);
const runs=[];
for(let repetition=1;repetition<=20;repetition++) for(const variant of ['main','head']) {
 const start=performance.now(); const utc=new Date().toISOString();
 let out,code=0;
 const samples=[]; let finished=false;
 const job=exec('tools/standalone-baseline/run.sh',['postgresql','--test-name-pattern=interrupted between writes'],{
  env:{...process.env,VW_BASELINE_BIN:`/private/tmp/db07-review-${variant}-bin`,VW_DB07_COMPARE_TAG:`${variant}-${repetition}`,VW_CONTAINER_CPUS:'2',VW_CONTAINER_MEMORY:'1536M'},timeout:180000,maxBuffer:8000000});
 const pid=job.child?.pid;
 const monitor=(async()=>{
  await delay(2000);
  while(!finished){
   const sample={utc:new Date().toISOString(),hostLoad:loadavg()};
   try {
    const {stdout}=await exec('container',['list','--format','json'],{timeout:2000});
    const db=JSON.parse(stdout).map(x=>x.configuration?.id??x.id).find(x=>x?.startsWith(`vw-baseline-${pid}-`));
    if(db){
     const resource=await exec('container',['stats',db,'--format','json','--no-stream'],{timeout:2500});
     sample.resource=JSON.parse(resource.stdout);
     const activity=await exec('container',['exec',db,'psql','--username=warden','--dbname=warden','-qXAt','-c',
      "SELECT coalesce(json_agg(json_build_object('pid',pid,'state',state,'waitType',wait_event_type,'wait',wait_event,'blockers',pg_blocking_pids(pid),'operation',split_part(trim(query),' ',1))), '[]') FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid()"],{timeout:2500});
     sample.activity=JSON.parse(activity.stdout);
    }
   } catch(e) {sample.observerError={code:e.code??null,killed:e.killed??false};}
   samples.push(sample);await delay(2000);
  }
 })();
 try{out=await job;}catch(e){out=e;code=e.code??-1;}finally{finished=true;await monitor;}

 const log=(out.stdout??'')+'\n'+(out.stderr??'');
 writeFileSync(`/private/tmp/db07-review-compare-full-${variant}-${repetition}.log`,log);
 const cases=[...log.matchAll(/DB07_POOL_COMPARE (\{[^\n]*\})/g)].map(m=>JSON.parse(m[1]));
 const record={variant,repetition,utc,durationMs:performance.now()-start,hostLoad:loadavg(),exitCode:code,cases,samples,
  initStatements:cases.reduce((s,c)=>s+c.initStatements.length,0),connectionsOpened:cases.reduce((s,c)=>s+c.connects,0),complete:cases.length===3};
 runs.push(record);console.log(JSON.stringify({variant,repetition,exitCode:code,init:record.initStatements,complete:record.complete}));
 writeFileSync('/private/tmp/db07-review-pool-compare-full.json',JSON.stringify({main:'48cc9e84',filter:'interrupted between writes',pairedAlternating:true,runs},null,2)+'\n');
}
