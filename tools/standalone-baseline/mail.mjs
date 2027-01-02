// An SMTP server on the loopback address that keeps every message, and can hold up or refuse them.

import { createServer } from "node:net";

export class MailSink {
    // Every message that was submitted, in order, whether it was accepted or not
    messages = [];
    refuse = false;
    #held = () => false;
    #released;
    #server;
    #sockets = new Set();

    static async start() {
        const sink = new MailSink();
        sink.#server = createServer((socket) => sink.#serve(socket));
        await new Promise((resolve, reject) => sink.#server.once("error", reject).listen(0, "127.0.0.1", resolve));
        return sink;
    }

    // The configuration of a server that sends its mail here
    get env() {
        return {
            SMTP_HOST: "127.0.0.1",
            SMTP_PORT: String(this.#server.address().port),
            SMTP_SECURITY: "off",
            SMTP_FROM: "vaultwarden@baseline.example",
            SMTP_EMBED_IMAGES: "false",
        };
    }

    // From now on no message that `matches` is answered until the returned function is called.
    hold(matches) {
        const { promise, resolve } = Promise.withResolvers();
        this.#held = matches;
        this.#released = promise;
        return resolve;
    }

    #serve(socket) {
        this.#sockets.add(socket);
        socket.on("close", () => this.#sockets.delete(socket));
        socket.on("error", () => {});
        let input = "";
        let to;
        let inMessage = false;
        socket.write("220 sink\r\n");
        socket.on("data", async (data) => {
            input += data;
            for (;;) {
                const end = inMessage ? "\r\n.\r\n" : "\r\n";
                const length = input.indexOf(end);
                if (length < 0) return;
                const part = input.slice(0, length);
                input = input.slice(length + end.length);
                if (inMessage) {
                    inMessage = false;
                    const message = { to, ...parse(part) };
                    this.messages.push(message);
                    if (this.#held(message)) await this.#released;
                    socket.write(this.refuse ? "550 refused\r\n" : "250 accepted\r\n");
                } else if (/^DATA/i.test(part)) {
                    inMessage = true;
                    socket.write("354 go ahead\r\n");
                } else {
                    to = part.match(/^RCPT TO:<(.*)>/i)?.[1] ?? to;
                    socket.write(/^QUIT/i.test(part) ? "221 bye\r\n" : "250 ok\r\n");
                }
            }
        });
    }

    async stop() {
        this.#sockets.forEach((socket) => socket.destroy());
        await new Promise((resolve) => this.#server.close(resolve));
    }
}

// The subject and the plain text of a message. That of the server comes before the HTML.
function parse(message) {
    const [, headers, body] = message.match(/(Content-Type: text\/plain[^]*?)\r\n\r\n([^]*?)\r\n--/);
    const quotedPrintable = /quoted-printable/i.test(headers);
    const text = quotedPrintable
        ? body.replace(/=\r\n/g, "").replace(/=([0-9A-F]{2})/g, (_, hex) => String.fromCharCode(parseInt(hex, 16)))
        : body;
    return { subject: message.match(/^Subject: (.*)$/m)[1].trim(), text: text.replaceAll("\r\n", "\n").trim() };
}
