// What round-trips.test.mjs and consistency.test.mjs share: a server behind a PostgresProxy, and the data they put in.

import { EXTERNAL_URL, Recorder, Server, encrypted } from "./lib.mjs";
import { PostgresProxy } from "./pg-proxy.mjs";

const DATABASE_URL = process.env.VW_BASELINE_DATABASE_URL;

// For the tests that need to see or interrupt what the server sends to the database
export const needsPostgres = {
    skip: (EXTERNAL_URL || !DATABASE_URL?.startsWith("postgresql:")) && "needs a server of its own on PostgreSQL",
};

// Creates the tables, for suites whose tests each start a server at the same time. Otherwise one of them would migrate
// while the others wait, and a test could see the statements of that.
export async function migrate() {
    await (await startThroughProxy()).stop();
}

// `stop` ends the server, then the proxy.
export async function startThroughProxy(env = {}) {
    const proxy = await PostgresProxy.start(DATABASE_URL);
    try {
        // No job may run in between
        const settings = { DATABASE_URL: proxy.url, JOB_POLL_INTERVAL_MS: "0", ...env };
        const server = await Server.start(settings);
        return {
            proxy,
            recorder: new Recorder(server),
            restart: () => server.restart(settings),
            stop: () => server.stop().finally(() => proxy.stop()),
        };
    } catch (e) {
        await proxy.stop();
        // Without most of the log that it has. `--test-force-exit` can cut a long report off, and then Node.js never ends.
        throw new Error(e.message.length > 2000 ? `${e.message.slice(0, 200)}\n...\n${e.message.slice(-1800)}` : e.message);
    }
}

export const many = (count, create) => Array.from({ length: count }, (_, i) => create(i));

export const login = (name, extra = {}) => ({
    type: 1,
    name: encrypted(name),
    favorite: false,
    login: { username: encrypted("username"), password: encrypted("password") },
    ...extra,
});

export const fileContent = "synthetic encrypted file";
export const sendData = (recorder, extra) => ({
    type: 0,
    authType: 2,
    key: encrypted("Send key"),
    name: encrypted("Send"),
    text: { text: encrypted("Send text"), hidden: false },
    deletionDate: recorder.inOneWeek.toISOString(),
    disabled: false,
    ...extra,
});
export const fileSendData = (recorder) =>
    sendData(recorder, { type: 1, text: null, file: { fileName: encrypted("file") }, fileLength: fileContent.length });

export const sync = (device) => device.ok("GET", "/api/sync?excludeDomains=true");

export const importData = (count) => ({
    ciphers: many(count, (i) => login(`item ${i}`)),
    folders: [],
    folderRelationships: [],
});

export const organizationData = (owner) => ({
    name: "Synthetic organization",
    billingEmail: owner.account.email,
    collectionName: encrypted("collection 0"),
    key: encrypted("organization key"),
    keys: { publicKey: "a2V5", encryptedPrivateKey: encrypted("organization private key") },
    planType: 0,
});

export const createOrganization = (owner) => owner.ok("POST", "/api/organizations", organizationData(owner));

export async function collectionsOf(owner, orgId) {
    const { data } = await owner.ok("GET", `/api/organizations/${orgId}/collections`);
    return data.map(({ id }) => id);
}

// Without mail, whoever has an account has accepted right away.
export const invite = (owner, orgId, collections, emails) =>
    owner.ok("POST", `/api/organizations/${orgId}/users/invite`, {
        emails,
        type: 2,
        groups: [],
        collections: collections.map((id) => ({ id, readOnly: false, hidePasswords: false, manage: false })),
        permissions: {},
    });

// Invites and confirms the accounts of `devices`. Returns the ids of their memberships.
export async function join(owner, orgId, collections, devices) {
    await invite(owner, orgId, collections, devices.map(({ account }) => account.email));
    const { data } = await owner.ok("GET", `/api/organizations/${orgId}/users`);
    const ids = devices.map(({ account }) => data.find(({ email }) => email === account.email).id);
    for (const id of ids) {
        await owner.ok("POST", `/api/organizations/${orgId}/users/${id}/confirm`, { key: encrypted("member key") });
    }
    return ids;
}
