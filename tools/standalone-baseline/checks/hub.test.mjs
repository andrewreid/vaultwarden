import assert from 'node:assert/strict';
import test from 'node:test';
import {Hub} from '../lib.mjs';

test('hub fixture delivers queued and waiting frames in FIFO order and retires a timed-out waiter',async(t)=>{
    const original=globalThis.WebSocket;
    let socket;
    globalThis.WebSocket=class {
        constructor(){socket=this;queueMicrotask(()=>this.onopen());}
        send(){this.deliver(Buffer.from('{}\x1e'));}
        deliver(bytes){const copy=Uint8Array.from(bytes);this.onmessage({data:copy.buffer});}
        close(){}
    };
    t.after(()=>{globalThis.WebSocket=original;});
    const hub=await Hub.connect(t,'http://fixture/notifications/hub');
    assert.equal(hub.handshake,'{}\x1e');
    socket.deliver([1]);assert.equal(hub.hasPendingFrame,true);
    assert.deepEqual(await hub.nextFrame(),Buffer.from([1]));
    const second=hub.nextFrame(),third=hub.nextFrame();
    socket.deliver([2]);socket.deliver([3]);
    assert.deepEqual(await second,Buffer.from([2]));assert.deepEqual(await third,Buffer.from([3]));
    await assert.rejects(hub.nextFrame('timeout control',5),/Timed out waiting until timeout control/);
    const afterTimeout=hub.nextFrame();socket.deliver([4]);
    assert.deepEqual(await afterTimeout,Buffer.from([4]));assert.equal(hub.hasPendingFrame,false);
});
