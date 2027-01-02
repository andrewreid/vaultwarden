// A notification tells about a change that was committed, and only about that: every route that used to announce one
// before its write, or although the write failed, runs here once with the write refused by the database and once without.

import assert from "node:assert/strict";

import { encrypted, Hub, PASSWORD_HASH, Recorder, signUp, until } from "./lib.mjs";
import { collectionsOf, createOrganization, join } from "./through-proxy.mjs";
import { isVaultRecovery } from "./bus-recovery-hints.mjs";

const ORG_KEYS = 6;
const LOG_OUT = 11;
const PASSWORD_CHANGED = 1001;
const USER_REMOVED = 1503;
const NEW_PASSWORD = Buffer.from("another synthetic hash").toString("base64");
const event = (message) => message[4][0];

async function nextNotification(hub, user) {
    const message=await hub.next();
    if (user) assert.ok(!isVaultRecovery(message,user),"covered ordinary delivery must not trigger recovery");
    return message;
}

async function onlyRecoveryPending(hub, user) {
    while(hub.hasPendingFrame) {
        const message=await hub.next();
        if (user) assert.ok(!isVaultRecovery(message,user),"zero recovery allowance for covered/refused writes");
        assert.fail("an extra notification");
    }
}

// The statements that make the database refuse to insert, update or delete the rows with this value, and that undo it. An upsert
// counts as an insert on all databases, also when it ends up updating the row. Saving an account that exists is no upsert
// on MySQL, but an update.
export function refusal(dialect, { table, operation, column = "uuid", value }) {
    assert.match(`${table} ${operation} ${column} ${value}`, /^[a-z_]+ (?:INSERT|UPDATE|DELETE) [a-z_]+ [\da-f-]{36}$/);
    const row = operation === "DELETE" ? "OLD" : "NEW";
    const matches = `${row}.${column} = '${value}'`;
    const trigger = `CREATE TRIGGER bus04_refuse BEFORE ${operation} ON ${table} FOR EACH ROW`;
    switch (dialect) {
        case "sqlite":
            return {
                create: `${trigger} WHEN ${matches} BEGIN SELECT RAISE(ABORT, 'BUS-04 refused'); END`,
                drop: "DROP TRIGGER bus04_refuse",
            };
        case "mysql":
            return {
                create: `DELIMITER //\n${table === "users" ? trigger.replace("INSERT", "UPDATE") : trigger} IF ${matches} THEN\nSIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'BUS-04 refused';\n`
                    + "END IF //\nDELIMITER ;\n",
                drop: "DROP TRIGGER bus04_refuse;\n",
            };
        case "postgresql":
            return {
                create: `CREATE FUNCTION bus04_refuse() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN RAISE EXCEPTION 'BUS-04 refused'; END $$;
                    ${trigger} WHEN (${matches}) EXECUTE FUNCTION bus04_refuse()`,
                drop: `DROP TRIGGER bus04_refuse ON ${table}; DROP FUNCTION bus04_refuse()`,
            };
        default: throw new Error(`Unknown database ${dialect}`);
    }
}

// Writes on `origin`, with the sockets of the affected account on every one of `listeners`. `refuse` takes what `refusal`
// does, and returns the function that ends it. The server has to log events.
export async function exerciseCommitOrder(t, { origin, listeners, refuse, recoveryHints = false }) {
    const recorder = new Recorder(origin);
    const secret = { masterPasswordHash: PASSWORD_HASH };
    const eventRange = new URLSearchParams({ start: recorder.inOneWeek.toISOString().replace(/^\d+/, "2000"), end: recorder.inOneWeek.toISOString() });
    const revisionOf = (device) => device.ok("GET", "/api/accounts/revision-date");

    async function connect(t, device) {
        const { token } = device;
        const user = recoveryHints ? (await device.ok("GET", "/api/accounts/profile")).id : undefined;
        const hubs = await Promise.all(listeners.map(({ url }) =>
            Hub.connect(t, `${url}/notifications/hub?access_token=${token}`)));
        return {
            // The next notification, which has to be the same on all of them
            async next() {
                const [first, ...others] = await Promise.all(hubs.map((hub) => nextNotification(hub, user)));
                for (const other of others) assert.deepEqual(other, first);
                return event(first);
            },
            async quiet(duration = 300) {
                const end = performance.now() + duration;
                await until("the sockets stay quiet", async () => {
                    for (const hub of hubs) await onlyRecoveryPending(hub, user);
                    return performance.now() >= end;
                });
            },
        };
    }

    // `device` belongs to the account that is told. `refused` names the row that the first attempt can't write.
    // `logged` counts the events of the change, for an operation whose event also has to wait for its commit.
    async function announcesOnce(name, { device, refused, type, context = null, logged = () => undefined, run }) {
        await t.test(name, async (t) => {
            const sockets = await connect(t, device);
            const restore = await refuse(refused);
            let answer;
            try {
                answer = await run();
            } finally {
                await restore();
            }
            assert.ok(answer.status >= 400, `the refused write was answered with ${answer.status}`);
            // The session still works, and its next change is the first thing that any socket hears of
            const marker = await device.ok("POST", "/api/folders", { name: encrypted("marker") });
            assert.equal((await sockets.next()).Payload.Id, marker.id, "a refused write was announced");
            assert.ok(!await logged(), "a refused write was logged as an event");

            const before = await revisionOf(device);
            answer = await run();
            assert.ok(answer.status < 300, `the write was answered with ${answer.status}: ${JSON.stringify(answer.body)}`);
            const update = await sockets.next();
            assert.equal(update.Type, type);
            assert.equal(update.ContextId, context);
            assert.ok(Date.parse(update.Payload.Date) > before, "the notification has the date of the change itself");
            await sockets.quiet();
            assert.equal(await logged() ?? 1, 1, "one event for the change");
        });
    }

    const userRow = (value) => ({ table: "users", operation: "INSERT", value });
    async function account(name) {
        const device = await signUp(recorder, name);
        return { device, id: (await device.ok("GET", "/api/accounts/profile")).id };
    }

    {
        const { device, id } = await account("password");
        const { id: orgId } = await createOrganization(device);
        await announcesOnce("password change", {
            device, refused: userRow(id), type: LOG_OUT, context: device.id,
            async logged() {
                const path = `/api/organizations/${orgId}/events?${eventRange}`;
                // The change ends this session as well
                if ((await device.call("GET", path)).status === 401) assert.equal((await device.login(NEW_PASSWORD)).status, 200);
                return (await device.ok("GET", path)).data.filter(({ type }) => type === PASSWORD_CHANGED).length;
            },
            run: () => device.call("POST", "/api/accounts/password", {
                ...secret, newMasterPasswordHash: NEW_PASSWORD, key: encrypted("password key"),
            }),
        });
    }
    {
        const { device, id } = await account("stamp");
        await announcesOnce("security stamp", {
            device, refused: userRow(id), type: LOG_OUT, run: () => device.call("POST", "/api/accounts/security-stamp", secret),
        });
    }
    {
        const { device, id } = await account("email");
        const newEmail = recorder.account("email-moved").email;
        await device.ok("POST", "/api/accounts/email-token", { ...secret, newEmail });
        await announcesOnce("email change", {
            device, refused: userRow(id), type: LOG_OUT, run: () => device.call("POST", "/api/accounts/email", {
                ...secret, newEmail, newMasterPasswordHash: NEW_PASSWORD, key: encrypted("email key"), token: "0",
            }),
        });
    }
    for (const action of ["deauth", "disable"]) {
        const { device, id } = await account(action);
        await announcesOnce(`administrative ${action}`, {
            device, refused: userRow(id), type: LOG_OUT,
            run: () => recorder.call("admin", "POST", `/admin/users/${id}/${action}`, { headers: { "Content-Type": "application/json" } }),
        });
    }

    const { device: owner } = await account("owner");
    const { device: member } = await account("member");
    const org = await owner.ok("POST", "/api/organizations", {
        name: "Synthetic organization", billingEmail: owner.account.email, collectionName: encrypted("collection"),
        key: encrypted("organization key"), planType: 0,
    });
    async function invite({ account: { email } }) {
        await owner.ok("POST", `/api/organizations/${org.id}/users/invite`, { emails: [email], type: 2, collections: [] });
        const { data } = await owner.ok("GET", `/api/organizations/${org.id}/users`);
        return data.find((user) => user.email === email).id;
    }
    const confirm = (membership, extra) => owner.call("POST", `/api/organizations/${org.id}/users/${membership}/confirm`,
        { key: encrypted("member key"), ...extra });
    const membership = await invite(member);
    const memberRow = (operation) => ({ table: "users_organizations", operation, value: membership });
    await announcesOnce("member confirmation", {
        device: member, refused: memberRow("INSERT"), type: ORG_KEYS, run: () => confirm(membership),
    });
    await announcesOnce("member removal", {
        device: member, refused: memberRow("DELETE"), type: ORG_KEYS,
        async logged() {
            const { data } = await owner.ok("GET", `/api/organizations/${org.id}/events?${eventRange}`);
            return data.filter((event) => event.type === USER_REMOVED && event.organizationUserId === membership).length;
        },
        run: () => owner.call("DELETE", `/api/organizations/${org.id}/users/${membership}`),
    });

    await t.test("a refused My Items provisioning rolls confirmation back and announces nothing", async (t) => {
        for (const policy of [3, 5]) {
            await owner.ok("PUT", `/api/organizations/${org.id}/policies/${policy}`, { policy: { enabled: true, data: null } });
        }
        const { device: late } = await account("late");
        const id = await invite(late);
        const sockets = await connect(t, late);
        const restore = await refuse({ table: "collections", operation: "INSERT", column: "org_uuid", value: org.id });
        let answer;
        try {
            answer = await confirm(id, { defaultUserCollectionName: encrypted("My Items") });
        } finally {
            await restore();
        }
        assert.ok(answer.status >= 400, `the refused collection was answered with ${answer.status}`);
        const { organizations } = await late.ok("GET", "/api/accounts/profile");
        assert.deepEqual(organizations, [], "an accepted member is absent from the confirmed-only profile");
        const listing = await owner.ok("GET", `/api/organizations/${org.id}/users`);
        assert.equal(listing.data.find((member) => member.id === id).status, 1, "the member remains accepted");
        await sockets.quiet();
    });
}

// A member can have access to an item directly, through a group and through both. Each connection gets one frame per
// change all the same, and the revision of every one of them advances. The server has to have groups enabled.
export async function exerciseOverlappingGrants(t, { origin, listeners, recoveryHints = false }) {
    const recorder = new Recorder(origin);
    const owner = await signUp(recorder, "grants-owner");
    const names = ["direct and group", "group", "direct", "no access"];
    const members = [];
    for (const name of names) members.push(await signUp(recorder, `grants-${name.replaceAll(" ", "-")}`));
    const { id: org } = await createOrganization(owner);
    const [collection] = await collectionsOf(owner, org);
    const [both, grouped, direct, none] = members;
    const [bothId] = await join(owner, org, [collection], [both, direct]);
    const [groupedId] = await join(owner, org, [], [grouped, none]);
    const { data } = await owner.ok("GET", `/api/organizations/${org}/users`);
    const ownerId = data.find(({ email }) => email === owner.account.email).id;
    // The owner has access to everything without it
    await owner.ok("POST", `/api/organizations/${org}/groups`, {
        name: "Synthetic group", externalId: null, users: [ownerId, bothId, groupedId],
        collections: [{ id: collection, readOnly: false, hidePasswords: false, manage: false }],
    });

    // The changes are made on another device of the owner than the one that listens
    const phone = recorder.device(owner.account, "android");
    assert.equal((await phone.login(PASSWORD_HASH, "0")).status, 200);
    const observers = await Promise.all([["organization-wide and group", phone], ...names.map((name, i) => [name, members[i]])]
        .map(async ([name, device]) => ({
            name, device, told: device !== none,
            user: recoveryHints ? (await device.ok("GET", "/api/accounts/profile")).id : undefined,
            hubs: await Promise.all(listeners.map(({ url }) =>
                Hub.connect(t, `${url}/notifications/hub?access_token=${device.token}`))),
        })));
    const revisions = () => Promise.all(observers.map(({ device }) => device.ok("GET", "/api/accounts/revision-date")));

    const content = (name) => ({ type: 2, organizationId: org, name: encrypted(name), secureNote: { type: 0 } });
    let id;
    for (const [change, type, run] of [
        ["create", 1, async () => ({ id } = await owner.ok("POST", "/api/ciphers/create",
            { cipher: content("shared"), collectionIds: [collection] }))],
        ["edit", 0, () => owner.ok("PUT", `/api/ciphers/${id}`, content("edited"))],
        ["delete", 2, () => owner.ok("DELETE", `/api/ciphers/${id}`)],
    ]) {
        const before = await revisions();
        await run();
        for (const { name, hubs, told, user } of observers) {
            for (const hub of told ? hubs : []) {
                const update = event(await nextNotification(hub, user));
                assert.deepEqual([update.Type, update.Payload.Id, update.ContextId], [type, id, owner.id], `${change}: ${name}`);
            }
        }
        await new Promise((resolve) => setTimeout(resolve, 300));
        for (const { hubs, user } of observers) {
            for (const hub of hubs) await onlyRecoveryPending(hub, user);
        }
        const after = await revisions();
        assert.deepEqual(after.map((revision, i) => revision > before[i]), observers.map(({ told }) => told), `${change}: the revisions`);
    }
}
