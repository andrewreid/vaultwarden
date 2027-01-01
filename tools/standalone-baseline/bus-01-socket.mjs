import { randomBytes } from "node:crypto";
import http from "node:http";
import https from "node:https";

export function openSocket(t, url, headers = {}) {
    const send = url.startsWith("https:") ? https.request : http.request;
    return new Promise((resolve, reject) => {
        const request = send(url, {
            agent: false,
            signal: AbortSignal.timeout(5_000),
            headers: {
                Connection: "Upgrade",
                Upgrade: "websocket",
                "Sec-WebSocket-Version": "13",
                "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
                ...headers,
            },
        });
        request.on("response", (response) => {
            response.destroy();
            resolve({ status: response.statusCode });
        });
        request.on("error", reject);
        request.on("upgrade", (response, socket, head) => {
            t.after(() => socket.destroy());
            resolve({ status: response.statusCode, socket, head });
        });
        request.end();
    });
}

export function clientFrame(headerByte, payload = Buffer.alloc(0)) {
    const mask = randomBytes(4);
    const large = payload.length > 125;
    const header = Buffer.alloc(large ? 10 : 2);
    header[0] = headerByte;
    header[1] = 0x80 | (large ? 127 : payload.length);
    if (large) header.writeBigUInt64BE(BigInt(payload.length), 2);
    return Buffer.concat([header, mask, payload.map((byte, index) => byte ^ mask[index % 4])]);
}

export const handshakeFrame = () => clientFrame(0x81, Buffer.from('{"protocol":"messagepack","version":1}\x1e'));
