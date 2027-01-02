// Measurement only: no request bodies, tokens, keys or SQL are retained.
import {execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {monitorEventLoopDelay} from 'node:perf_hooks';
import {setTimeout as delay} from 'node:timers/promises';
const exec=promisify(execFile);
const cpuSeconds=async(pid)=>{const {stdout}=await exec('ps',['-p',String(pid),'-o','time=']);
    return stdout.trim().split(':').reduce((n,p)=>n*60+Number(p),0);};
export function measureWave(lab,profile){
    const start=performance.now(),cpu=process.cpuUsage(),util=performance.eventLoopUtilization();
    const lag=monitorEventLoopDelay({resolution:20});lag.enable();
    const samples=[];let stopped=false,databaseId;
    const sample=async()=>{
        try{
            const servers=Object.fromEntries(await Promise.all(['A','B'].map(async(r)=>[r,await cpuSeconds(lab.server(r).pid)])));
            const docker=lab.db.backend==='docker';
            if(docker&&!databaseId)databaseId=(await exec('docker',['ps','-q','--filter',`label=com.docker.compose.project=${lab.db.project}`])).stdout.trim().split('\n')[0];
            const {stdout}=await exec(docker?'docker':'/opt/homebrew/bin/container',docker?
                ['stats','--no-stream','--format','{{.CPUPerc}}',databaseId]:['stats','--no-stream',lab.db.project],{timeout:8_000});
            const match=docker?stdout.match(/([\d.]+)%/):stdout.split('\n')[1]?.match(/([\d.]+)%/);
            samples.push({utc:new Date().toISOString(),elapsedMs:performance.now()-start,serverCpuSeconds:servers,postgresCpuPercent:match?Number(match[1]):null});
        }catch(error){samples.push({utc:new Date().toISOString(),measurementError:error.name});}
    };
    const sampling=(async()=>{await sample();while(!stopped){await delay(1_000);if(!stopped)await sample();}})();
    return async()=>{stopped=true;await sampling;await sample();lag.disable();
        const elapsedMs=performance.now()-start,usage=process.cpuUsage(cpu);
        const checkout=Object.fromEntries(['A','B'].map((r)=>{const counts={};
            for(const [,stage]of lab.server(r).log.matchAll(/BUS05 capacity checkout_failure=([\w-]+)/g))counts[stage]=(counts[stage]??0)+1;
            return [r,counts];}));
        const result={profile,elapsedMs,harnessCpuMs:(usage.user+usage.system)/1_000,
            eventLoopUtilization:performance.eventLoopUtilization(util).utilization,
            eventLoopLagP99Ms:lag.percentile(99)/1e6,eventLoopLagMaxMs:lag.max/1e6,checkout,samples};
        lab.event('bus05-wave-resources',result);console.log('BUS05 wave-resources '+JSON.stringify(result));return result;
    };
}
export async function clientOutcome(rows,client,stage,action){
    const start=performance.now(),utc=new Date().toISOString();
    try{const result=await action();rows.push({client,stage,utc,durationMs:performance.now()-start,
        status:result.status??null,error:result.errorName??null});return result;}
    catch(error){rows.push({client,stage,utc,durationMs:performance.now()-start,status:null,error:error.name});throw error;}
}
