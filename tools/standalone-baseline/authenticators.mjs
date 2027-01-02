// What a client has besides its master password: TOTP codes, a WebAuthn authenticator, a mailbox, and the key that the
// server signs its tokens with. Only what Node.js ships with is used.

import { createHash, createHmac, createSign, generateKeyPairSync, randomBytes } from "node:crypto";
import { createServer } from "node:net";

import { until } from "./lib.mjs";

const PERIOD = 30;

// The code of a base32 secret at a time step: RFC 6238 with the parameters that authenticator apps default to.
function totp(secret, step) {
    const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    const bits = [...secret].map((char) => alphabet.indexOf(char).toString(2).padStart(5, "0")).join("");
    const key = Buffer.from(bits.match(/.{8}/g).map((byte) => parseInt(byte, 2)));
    const counter = Buffer.alloc(8);
    counter.writeBigUInt64BE(BigInt(step));
    const hash = createHmac("sha1", key).update(counter).digest();
    const code = hash.readUInt32BE(hash.at(-1) & 0x0f) & 0x7fffffff;
    return String(code % 1_000_000).padStart(6, "0");
}

// Three codes that the server takes one after the other, without waiting for the next time step: it accepts one step of
// drift either way, but no step at or before the last used one. The first has to be used right away. The others stay
// valid for at least one time step.
export async function totpCodes(secret) {
    const now = () => Date.now() / 1000;
    await until("a time step doesn't end soon", () => now() % PERIOD < PERIOD - 5);
    const step = Math.floor(now() / PERIOD);
    return [-1, 0, 1].map((drift) => totp(secret, step + drift));
}

// Only what an authenticator sends: small maps, byte strings, text and integers.
function cbor(value) {
    const head = (major, length) => {
        if (length < 24) return Buffer.from([(major << 5) | length]);
        if (length < 256) return Buffer.from([(major << 5) | 24, length]);
        return Buffer.from([(major << 5) | 25, length >> 8, length & 0xff]);
    };
    if (Number.isInteger(value)) return value < 0 ? head(1, -1 - value) : head(0, value);
    if (Buffer.isBuffer(value)) return Buffer.concat([head(2, value.length), value]);
    if (typeof value === "string") return Buffer.concat([head(3, Buffer.byteLength(value)), Buffer.from(value)]);
    return Buffer.concat([head(5, value.size), ...[...value].flatMap(([k, v]) => [cbor(k), cbor(v)])]);
}

const FLAGS = { userPresent: 0x01, userVerified: 0x04, attestedCredential: 0x40 };
const sha256 = (data) => createHash("sha256").update(data).digest();

// A WebAuthn authenticator with one discoverable credential, which verifies its user and counts its signatures.
export class Authenticator {
    #keys = generateKeyPairSync("ec", { namedCurve: "P-256" });
    #id = randomBytes(32);
    #counter = 0;
    #userHandle;

    constructor(origin) {
        this.origin = origin;
    }

    // Another device with the same key and counter
    copy() {
        const copy = new Authenticator(this.origin);
        copy.#keys = this.#keys;
        copy.#id = this.#id;
        copy.#counter = this.#counter;
        copy.#userHandle = this.#userHandle;
        return copy;
    }

    #clientData(type, challenge) {
        return Buffer.from(JSON.stringify({ type, challenge, origin: this.origin, crossOrigin: false }));
    }

    #authenticatorData(flags, credential = Buffer.alloc(0)) {
        const counter = Buffer.alloc(4);
        counter.writeUInt32BE(++this.#counter);
        const rpIdHash = sha256(new URL(this.origin).hostname);
        const allFlags = flags | FLAGS.userPresent | FLAGS.userVerified;
        return Buffer.concat([rpIdHash, Buffer.from([allFlags]), counter, credential]);
    }

    #response(response) {
        const id = this.#id.toString("base64url");
        const encoded = Object.entries(response).map(([key, value]) => [key, value.toString("base64url")]);
        return { id, rawId: id, type: "public-key", extensions: {}, response: Object.fromEntries(encoded) };
    }

    // The answer to the options for a new credential
    register(options) {
        this.#userHandle = Buffer.from(options.user.id, "base64url");
        const { x, y } = this.#keys.publicKey.export({ format: "jwk" });
        const publicKey = cbor(
            new Map([
                [1, 2],
                [3, -7],
                [-1, 1],
                [-2, Buffer.from(x, "base64url")],
                [-3, Buffer.from(y, "base64url")],
            ]),
        );
        const credential = Buffer.concat([Buffer.alloc(16), Buffer.from([0, this.#id.length]), this.#id, publicKey]);
        const attestation = new Map([
            ["fmt", "none"],
            ["attStmt", new Map()],
            ["authData", this.#authenticatorData(FLAGS.attestedCredential, credential)],
        ]);
        return this.#response({
            attestationObject: cbor(attestation),
            clientDataJson: this.#clientData("webauthn.create", options.challenge),
        });
    }

    // The answer to the options for a login
    sign(options) {
        const clientDataJson = this.#clientData("webauthn.get", options.challenge);
        const authenticatorData = this.#authenticatorData(0);
        const signature = createSign("sha256")
            .update(Buffer.concat([authenticatorData, sha256(clientDataJson)]))
            .sign(this.#keys.privateKey);
        return this.#response({ authenticatorData, clientDataJson, signature, userHandle: this.#userHandle });
    }
}

// Accepts every mail that the server sends, and keeps them in memory.
export class Mailbox {
    #mails = [];
    #server;
    #refusing = false;
    #deliveryHold;

    static async open() {
        const mailbox = new Mailbox();
        mailbox.#server = createServer((socket) => mailbox.#receive(socket));
        await new Promise((resolve, reject) =>
            mailbox.#server.once("error", reject).listen(0, "127.0.0.1", resolve),
        );
        return mailbox;
    }

    get env() {
        return {
            SMTP_HOST: "127.0.0.1",
            SMTP_PORT: String(this.#server.address().port),
            SMTP_SECURITY: "off",
            SMTP_FROM: "vaultwarden@baseline.example",
        };
    }

    #receive(socket) {
        let input = "";
        let content = false;
        socket.on("error", () => socket.destroy());
        socket.write("220 baseline\r\n");
        socket.on("data", (data) => {
            input += data;
            for (;;) {
                const end = input.indexOf(content ? "\r\n.\r\n" : "\r\n");
                if (end < 0) return;
                const part = input.slice(0, end);
                input = input.slice(end + (content ? 5 : 2));
                if (content) {
                    this.#mails.push(part);
                    content = false;
                    const hold = this.#deliveryHold;
                    if (hold) {
                        hold.arrived();
                        hold.released.then(() => socket.write("250 OK\r\n"));
                    } else {
                        socket.write("250 OK\r\n");
                    }
                } else if (this.#refusing && /^MAIL FROM:/i.test(part)) {
                    socket.write("550 Mail refused for this test\r\n");
                } else if (/^DATA/i.test(part)) {
                    content = true;
                    socket.write("354 Go ahead\r\n");
                } else if (/^QUIT/i.test(part)) {
                    socket.end("221 Bye\r\n");
                } else {
                    socket.write("250 OK\r\n");
                }
            }
        });
    }

    // The code in the oldest mail to `email` that has one and wasn't returned before
    code(email) {
        return until(`a code is sent to ${email}`, () => {
            for (const [index, mail] of this.#mails.entries()) {
                const code = mail.includes(`To: ${email}`) && mail.match(/verification code is: (\d+)/)?.[1];
                if (!code) continue;
                this.#mails.splice(index, 1);
                return code;
            }
        });
    }

    holdDelivery() {
        const started = Promise.withResolvers();
        const released = Promise.withResolvers();
        this.#deliveryHold = { arrived: started.resolve, released: released.promise };
        return {
            arrived: started.promise,
            release: () => { this.#deliveryHold = undefined; released.resolve(); },
        };
    }

    deliveryCountFor(deviceName) {
        return this.#mails.filter((mail) => mail.toLowerCase().includes(deviceName.toLowerCase())).length;
    }

    get deliveryCount() {
        return this.#mails.length;
    }

    refuseMail() {
        this.#refusing = true;
    }

    acceptMail() {
        this.#refusing = false;
    }

    close() {
        this.#server.close();
    }
}

export const claims = (jwt) => JSON.parse(Buffer.from(jwt.split(".")[1], "base64url"));

// A signing key for the server, so that a test can issue tokens that only differ from a real one in what it changes.
export class SigningKey {
    #keys = generateKeyPairSync("rsa", { modulusLength: 2048 });

    get pem() {
        return this.#keys.privateKey.export({ type: "pkcs1", format: "pem" });
    }

    reissue(jwt, changes) {
        const payload = Buffer.from(JSON.stringify({ ...claims(jwt), ...changes })).toString("base64url");
        const content = `${jwt.split(".")[0]}.${payload}`;
        return `${content}.${createSign("sha256").update(content).sign(this.#keys.privateKey, "base64url")}`;
    }
}
