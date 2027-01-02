// Preserve the existing durable ledger while keeping fsync off the SQL proxy's event loop.
import {Worker,isMainThread,parentPort,workerData} from 'node:worker_threads';
import {Ledger} from './ledger.mjs';

if(!isMainThread){
    const ledger=new Ledger(workerData.path),pending=new Map();
    parentPort.on('message',async(message)=>{
        if(message.kind==='answer'){
            const {resolve,reject}=pending.get(message.call);pending.delete(message.call);
            if(message.error){const error=message.error.name==='TypeError'?new TypeError(message.error.message):new Error(message.error.message);error.name=message.error.name;reject(error);}
            else resolve({status:message.status,body:message.witness});
            return;
        }
        try{
            if(message.kind==='seal'){
                ledger.seal(message.offered);parentPort.postMessage({kind:'sealed',call:message.call});return;
            }
            const result=await ledger.attempt(message.replica,message.effect,()=>new Promise((resolve,reject)=>{
                pending.set(message.call,{resolve,reject});parentPort.postMessage({kind:'send',call:message.call});
            }),(body)=>body);
            parentPort.postMessage({kind:'done',call:message.call,id:result.id,outcome:result.outcome});
        }catch(error){parentPort.postMessage({kind:'error',call:message.call,error:{name:error.name,message:error.message}});}
    });
    parentPort.postMessage({kind:'ready'});
}

export class WorkerLedger{
    #worker;#ready;#calls=new Map();#next=0;#closed=false;#sendDelays=[];
    constructor(path){
        this.path=path;
        this.#worker=new Worker(new URL(import.meta.url),{workerData:{path}});
        this.#ready=new Promise((resolve,reject)=>{
            this.#worker.once('error',reject);
            this.#worker.on('message',(message)=>{if(message.kind==='ready')resolve();else void this.#message(message);});
        });
        this.#worker.on('error',(error)=>{for(const call of this.#calls.values())call.reject(error);this.#calls.clear();});
    }
    async #message(message){
        const call=this.#calls.get(message.call);
        if(!call)return;
        if(message.kind==='send'){
            this.#sendDelays.push(performance.now()-call.started);
            try{
                call.answer=await call.send();
                const witness=call.answer.status>=200&&call.answer.status<300?await call.witness(call.answer.body):{};
                this.#worker.postMessage({kind:'answer',call:message.call,status:call.answer.status,witness});
            }catch(error){
                call.error=error;
                this.#worker.postMessage({kind:'answer',call:message.call,error:{name:error.name,message:error.message}});
            }
            return;
        }
        this.#calls.delete(message.call);
        if(message.kind==='error'){
            const error=call.error??new Error(message.error.message);error.name=message.error.name;call.reject(error);
        }else if(message.kind==='sealed')call.resolve();
        else call.resolve({...call.answer,id:message.id,outcome:message.outcome,errorName:call.error?.name});
    }
    async attempt(replica,effect,send,witness=()=>({})){
        await this.#ready;
        const call=++this.#next;
        return new Promise((resolve,reject)=>{
            this.#calls.set(call,{resolve,reject,send,witness,started:performance.now()});
            this.#worker.postMessage({kind:'attempt',call,replica,effect});
        });
    }
    async seal(offered){
        await this.#ready;
        const call=++this.#next;
        return new Promise((resolve,reject)=>{
            this.#calls.set(call,{resolve,reject});this.#worker.postMessage({kind:'seal',call,offered});
        });
    }
    diagnostics(){
        const sendDelaysMs=this.#sendDelays;this.#sendDelays=[];
        return {sendDelaysMs,eventLoop:this.#worker.performance.eventLoopUtilization()};
    }
    async close(){
        if(this.#closed)return;this.#closed=true;
        for(const call of this.#calls.values())call.reject(new Error('ledger closed'));
        this.#calls.clear();await this.#worker.terminate();
    }
}
