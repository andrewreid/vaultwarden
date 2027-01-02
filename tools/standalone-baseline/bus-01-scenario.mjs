import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import {
    decodeMessage, encrypted, EXTERNAL_URL, Hub, matchesExpected, PASSWORD_HASH, Recorder, Server, signUp, until,
} from "./lib.mjs";
import { startRelay } from "./bus-01-relay.mjs";
import { openSocket } from "./bus-01-socket.mjs";
import { isVaultRecovery } from "./bus-recovery-hints.mjs";

const HANDSHAKE = "7b7d1e";
const event = (message) => message[4][0];
const name = (label) => ({ name: encrypted(label) });
const note = (label, organizationId) => ({
    ...name(label), type: 2, secureNote: { type: 0 }, organizationId,
});

// Keep every byte except the contents of live UUID strings and timestamp64 extensions.
// The decoder supplies their exact spans, so the length and encoding markers are still compared.
function recording(recorder) {
    const ids = new Map();
    const remember = (value, label) => {
        assert.match(value, /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/);
        assert.ok(!ids.has(value), `Unexpected reused UUID for ${label}`);
        ids.set(value, `<${label}>`);
        return value;
    };
    const scalar = (value) => {
        if (ids.has(value)) return ids.get(value);
        if (typeof value === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{6}Z$/.test(value)) {
            const time = Date.parse(value);
            assert.ok(time >= recorder.started - 60_000 && time <= Date.now() + 60_000, `Unexpected timestamp ${value}`);
            return "<date>";
        }
        return value;
    };
    const normalize = (value) => {
        if (Array.isArray(value)) return value.map(normalize);
        if (value && typeof value === "object") {
            return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, normalize(item)]));
        }
        return scalar(value);
    };
    const wire = (frame) => {
        let hex = "";
        let last = 0;
        const decoded = decodeMessage(frame, (value, bytes) => {
            const placeholder = scalar(value);
            if (placeholder === value) return;
            const start = bytes.byteOffset - frame.byteOffset;
            hex += frame.subarray(last, start).toString("hex") + (placeholder === "<date>" ? "<timestamp64>" : placeholder);
            last = start + bytes.length;
        });
        return { hex: hex + frame.subarray(last).toString("hex"), decoded: normalize(decoded) };
    };
    return { remember, normalize, wire };
}

// One subscription held on several replicas, which all have to receive the same bytes in the same order
class Subscription {
    static async connect(t, listeners, path, recoveryHints = false) {
        const subscription = new Subscription();
        subscription.recoveryHints = recoveryHints;
        subscription.recoveries = 0;
        subscription.vaultRecoveries = new Set();
        subscription.approvalRepeats = listeners.map(() => 0);
        subscription.hubs = await Promise.all(listeners.map(({ url }) => Hub.connect(t, url + path)));
        for (const { handshake } of subscription.hubs) assert.equal(handshake, subscription.handshake);
        return subscription;
    }

    get handshake() {
        return this.hubs[0].handshake;
    }

    get hasPendingFrame() {
        return this.hubs.some((hub) => hub.hasPendingFrame);
    }

    sendFrame(frame) {
        for (const hub of this.hubs) hub.sendFrame(frame);
    }

    async nextFrame(description, timeout, expectedType) {
        const [first, ...others] = await Promise.all(this.hubs.map(async (hub, index) => {
            if (!this.recoveryHints) return hub.nextFrame(description && `${description} on replica ${index + 1}`, timeout);
            const deadline = performance.now() + (timeout ?? 15_000);
            for (;;) {
                const frame = await hub.nextFrame(description && `${description} on replica ${index + 1}`, deadline - performance.now());
                if (!this.recovery(frame, index)) return frame;
            }
        }));
        for (const frame of others) assert.deepEqual(frame, first, `${description} with the same bytes on every replica`);
        return first;
    }

    expectRecovery(cause, minimumRevision) {
        this.recoveryCause = {cause,minimumRevision};
    }

    recovery(frame, replica = 0) {
        if (!this.recoveryHints) return false;
        if (this.approvedFrame?.equals(frame)) {
            const limit = 1+Math.floor((performance.now()-this.approvedSince)/5_000);
            assert.ok(++this.approvalRepeats[replica] <= limit,"at most one repeated approved-request frame per five-second probe");
            this.recoveries++;return true;
        }
        const decoded=decodeMessage(frame);
        if (!isVaultRecovery(decoded,this.user)) return false;
        assert.ok(this.recoveryCause,"healthy delivery has no recovery allowance without a named cause");
        assert.ok(!this.vaultRecoveries.has(replica),`${this.recoveryCause.cause}: exactly one recovery per connection`);
        assert.ok(Date.parse(decoded[4][0].Payload.Date)>=this.recoveryCause.minimumRevision,this.recoveryCause.cause);
        this.vaultRecoveries.add(replica);this.recoveries++;return true;
    }

    async assertQuiet(label) {
        for (const [index,hub] of this.hubs.entries()) {
            if (!this.recoveryHints) assert.equal(hub.hasPendingFrame, false, `${label} got an extra frame`);
            else while (hub.hasPendingFrame) assert.ok(this.recovery(await hub.nextFrame(),index), `${label} got an extra ordinary frame`);
        }
    }

    async next() {
        return decodeMessage(await this.nextFrame());
    }
}

// Every write goes to `origin`. The sockets are on the `listeners`: by default there too, as in a standalone installation.
export async function exercise(t, origin, push, { sockets = true, listeners = [origin], recoveryHints = false, requestComparison, paceWritesMs = 0 } = {}) {
    class PacedRecorder extends Recorder {
        async call(actor,method,path,options) {
            if (paceWritesMs && !["GET","HEAD"].includes(method)) await delay(paceWritesMs);
            return super.call(actor,method,path,options);
        }
    }
    const recorder = paceWritesMs ? new PacedRecorder(origin) : new Recorder(origin);
    const approvalTimes = new Map();
    const { remember, normalize, wire } = recording(recorder);
    const steps = {};
    const hubs = new Map();
    const users = new Map();
    const pushEvents = [];
    const authenticated = ({ token }) => Subscription.connect(t, listeners, `/notifications/hub?access_token=${token}`, recoveryHints);
    function watch(label, hub, device) {
        assert.equal(Buffer.from(hub.handshake).toString("hex"), HANDSHAKE, `${label} handshake`);
        hub.user = users.get(device?.account);
        hubs.set(label, { hub, device: device?.id, account: device?.account });
    }

    const web = await signUp(recorder, "alice");
    const member = await signUp(recorder, "bob");
    const outsider = await signUp(recorder, "outsider");
    const restricted = await signUp(recorder, "restricted");
    const phone = recorder.device(web.account, "android");
    const tablet = recorder.device(web.account, "ios");
    const bobPhone = recorder.device(member.account, "android");
    const alice = ["alice web", "alice Android", "alice iOS"];
    const bob = ["bob web", "bob Android"];
    const orgUsers = [...alice, ...bob];
    const webActors = new Map([[web.id, alice[0]], [member.id, bob[0]]]);

    async function registerPush(label, device, type) {
        await device.ok("PUT", `/api/devices/identifier/${device.id}/token`, { pushToken: `synthetic ${label}` });
        const registration = push.registrations.at(-1);
        assert.equal(registration.body.identifier, device.id);
        assert.equal(registration.body.type, Number(type));
        remember(registration.body.deviceId, `${label} push registration`);
    }

    for (const [label, device, type] of [
        [alice[0], web], [alice[1], phone, "0"], [alice[2], tablet, "1"],
        [bob[0], member], [bob[1], bobPhone, "0"], ["outsider", outsider], ["restricted", restricted],
    ]) {
        if (type) assert.equal((await device.login(PASSWORD_HASH, type)).status, 200, `${label} login`);
        remember(device.id, label);
        if (push && type) await registerPush(label, device, type);
        if (sockets) watch(label, await authenticated(device), device);
    }
    const userId = async (device, label) => {
        const id = remember((await device.ok("GET", "/api/accounts/profile")).id, label);
        users.set(device.account, id);
        for (const { hub, account } of hubs.values()) if (account === device.account) hub.user = id;
        return id;
    };
    const aliceId = await userId(web, "alice");
    const bobId = await userId(member, "bob");
    await userId(outsider, "outsider account");
    const restrictedId = await userId(restricted, "restricted account");
    const liveSince = performance.now();

    if (!sockets) {
        const { status: authenticatedHub } = await openSocket(t, `${origin.url}/notifications/hub?access_token=${web.token}`);
        const { status: anonymousHub } = await openSocket(t, `${origin.url}/notifications/anonymous-hub?token=synthetic`);
        matchesExpected(t, "bus-02.disabled-hubs", { authenticated: authenticatedHub, anonymous: anonymousHub });
    }

    async function delivered(label, recipients, type, { id, revision } = {}) {
        if (!sockets) return;
        const frames = await Promise.all(recipients.map((key) => hubs.get(key).hub.nextFrame(`${key} receives ${label}`, undefined, type)));
        const [first, ...others] = frames;
        const update = event(decodeMessage(first));
        assert.equal(update.Type, type, `${label} update type`);
        if (id !== undefined) assert.equal(update.Payload.Id, id, `${label} payload ID`);
        if (revision !== undefined) assert.equal(update.Payload.RevisionDate, revision, `${label} revision date`);
        for (const frame of others) assert.deepEqual(frame, first, `${label} must deliver identical bytes to every socket`);
        if (recoveryHints && type === 16) {
            for (const key of recipients) if (!hubs.get(key).device) {
                hubs.get(key).hub.approvedFrame = first;
                hubs.get(key).hub.approvedSince = approvalTimes.get(id) ?? performance.now();
            }
        }
        if (push) pushEvents.push({ process: "origin", update });
        steps[label] = {
            sockets: recipients,
            clientsAfterContextFilter: recipients.filter((key) =>
                update.ContextId == null || update.ContextId !== hubs.get(key).device),
            ...wire(first),
        };
        return update;
    }

    // A later event on each ordered stream exposes unexpected deliveries and duplicate frames from earlier steps.
    async function marker(device, recipients, label) {
        const { id } = await device.ok("POST", "/api/folders", name(label));
        remember(id, label);
        await delivered(label, recipients, 7, { id });
    }

    async function checkUserRevision(device, update) {
        if (sockets) assert.equal(Date.parse(update.Payload.Date), await device.ok("GET", "/api/accounts/revision-date"));
    }
    async function additionalCoveredStep(type,id) {
        const frames=await Promise.all(alice.map((key)=>hubs.get(key).hub.nextFrame("additional covered route",undefined,type)));
        for (const frame of frames) {
            const update=event(decodeMessage(frame));
            assert.equal(update.Type,type);
            if(id)assert.equal(update.Payload.Id,id);
            assert.deepEqual(frame,frames[0]);
        }
    }

    const folder = await phone.ok("POST", "/api/folders", name("folder"));
    remember(folder.id, "folder");
    await delivered("folder create", alice, 7, { id: folder.id, revision: folder.revisionDate });
    const folderEdit = await phone.ok("PUT", `/api/folders/${folder.id}`, name("folder edit"));
    await delivered("folder update", alice, 8, { id: folder.id, revision: folderEdit.revisionDate });
    await phone.ok("DELETE", `/api/folders/${folder.id}`);
    await delivered("folder delete", alice, 3, { id: folder.id, revision: folderEdit.revisionDate });

    const cipher = await phone.ok("POST", "/api/ciphers", note("note"));
    remember(cipher.id, "cipher");
    await delivered("cipher create", alice, 1, { id: cipher.id, revision: cipher.revisionDate });
    const edit = await web.ok("PUT", `/api/ciphers/${cipher.id}`, note("note edit"));
    await delivered("cipher update from web", alice, 0, { id: cipher.id, revision: edit.revisionDate });
    await phone.ok("PUT", `/api/ciphers/${cipher.id}/delete`);
    await delivered("cipher trash", alice, 0, { id: cipher.id });
    const restored = await phone.ok("PUT", `/api/ciphers/${cipher.id}/restore`);
    await delivered("cipher restore", alice, 0, { id: cipher.id, revision: restored.revisionDate });
    await phone.ok("DELETE", `/api/ciphers/${cipher.id}`);
    await delivered("cipher delete", alice, 2, { id: cipher.id, revision: restored.revisionDate });

    await phone.ok("POST", "/api/ciphers/import", { ciphers: [note("imported note")], folders: [], folderRelationships: [] });
    await delivered("vault refresh after import", alice, 5);
    const imported = (await phone.ok("GET", "/api/ciphers")).data;
    assert.equal(imported.length, 1);
    await phone.ok("PUT", "/api/ciphers/archive", { ids: [imported[0].id] });
    await delivered("cipher refresh after bulk archive", alice, 4);
    if(recoveryHints){
        await phone.ok("POST","/api/ciphers/purge",{masterPasswordHash:PASSWORD_HASH});
        await additionalCoveredStep(5);
    }

    const sendData = {
        ...name("Send"), type: 0, authType: 2, key: encrypted("Send key"),
        text: { text: encrypted("text"), hidden: false },
        deletionDate: recorder.inOneWeek.toISOString(), disabled: false,
    };
    const send = await phone.ok("POST", "/api/sends", sendData);
    remember(send.id, "Send");
    await delivered("Send create", alice, 12, { id: send.id, revision: send.revisionDate });
    const editedSend = await phone.ok("PUT", `/api/sends/${send.id}`, { ...sendData, ...name("Send edit") });
    await delivered("Send update", alice, 13, { id: send.id, revision: editedSend.revisionDate });
    const grant = await recorder.call("Send visitor", "POST", "/identity/connect/token", {
        form: { grant_type: "send_access", client_id: "send", scope: "api.send.access", send_id: send.accessId },
    });
    assert.equal(grant.status, 200);
    const access = await recorder.call("Send visitor", "POST", "/api/sends/access", { token: grant.body.access_token });
    assert.equal(access.status, 200);
    const accessedSend = await phone.ok("GET", `/api/sends/${send.id}`);
    await delivered("Send anonymous access", alice, 13, { id: send.id, revision: accessedSend.revisionDate });
    await phone.ok("DELETE", `/api/sends/${send.id}`);
    await delivered("Send delete", alice, 14, { id: send.id, revision: accessedSend.revisionDate });
    if(recoveryHints){
        const {fileSendData,fileContent}=await import("./through-proxy.mjs");
        const reserved=await phone.ok("POST","/api/sends/file/v2",fileSendData(recorder));
        assert.equal((await phone.upload(`/api${reserved.url}`,encrypted("file"),fileContent)).status,200);
        await additionalCoveredStep(12,reserved.sendResponse.id);
        const granted=await recorder.call("file Send visitor","POST","/identity/connect/token",{
            form:{grant_type:"send_access",client_id:"send",scope:"api.send.access",send_id:reserved.sendResponse.accessId},
        });
        assert.equal(granted.status,200);
        const visited=await recorder.call("file Send visitor","POST",`/api/sends/access/file/${reserved.sendResponse.file.id}`,{token:granted.body.access_token});
        assert.equal(visited.status,200);
        await additionalCoveredStep(13,reserved.sendResponse.id);
        await phone.ok("DELETE",`/api/sends/${reserved.sendResponse.id}`);
        await additionalCoveredStep(14,reserved.sendResponse.id);
    }
    await phone.ok("PUT", "/api/settings/domains", { equivalentDomains: [["a.example", "b.example"]] });
    await checkUserRevision(web, await delivered("settings refresh", alice, 10));

    const org = await phone.ok("POST", "/api/organizations", {
        name: "Synthetic notification organization", billingEmail: web.account.email,
        collectionName: encrypted("collection"), key: encrypted("organization key"), planType: 0,
    });
    remember(org.id, "organization");
    const { data: collections } = await phone.ok("GET", `/api/organizations/${org.id}/collections`);
    const collection = { id: remember(collections[0].id, "collection"), readOnly: false, hidePasswords: false, manage: false };
    const owned = await phone.ok("POST", "/api/ciphers/create", {
        cipher: note("organization note before invite", org.id), collectionIds: [collection.id],
    });
    remember(owned.id, "organization cipher before invite");
    const ownedEvent = await delivered("organization cipher with one recipient", alice, 1, { id: owned.id });
    if (sockets) assert.ok(ownedEvent.Payload.RevisionDate > owned.revisionDate, "collection hint revision is newer than the cipher");
    async function confirm(device, access, recipients, id, label) {
        await phone.ok("POST", `/api/organizations/${org.id}/users/invite`, {
            emails: [device.account.email], type: 2, collections: access,
        });
        const { data: members } = await phone.ok("GET", `/api/organizations/${org.id}/users`);
        const { id: membership } = members.find(({ email }) => email === device.account.email);
        await phone.ok("POST", `/api/organizations/${org.id}/users/${membership}/confirm`, { key: encrypted(label) });
        const update = await delivered(label, recipients, 6);
        if (sockets) assert.equal(update.Payload.UserId, id);
        await checkUserRevision(device, update);
    }
    await confirm(member, [collection], bob, bobId, "organization keys after confirmation");
    await confirm(restricted, [], ["restricted"], restrictedId, "organization keys without collection access");
    if (recoveryHints) {
        // These routes intentionally publish no client frame. Their committed steps must travel as Covered.
        const {data:members}=await phone.ok("GET",`/api/organizations/${org.id}/users`);
        const owner=members.find(({email})=>email===web.account.email).id;
        const bobMember=members.find(({email})=>email===member.account.email).id;
        const grants={name:"Covered administration",externalId:null,users:[owner,bobMember],collections:[collection]};
        const group=await phone.ok("POST",`/api/organizations/${org.id}/groups`,grants);
        await phone.ok("PUT",`/api/organizations/${org.id}/groups/${group.id}`,{...grants,name:"Covered group edit"});
        await phone.ok("PUT",`/api/organizations/${org.id}/collections/${collection.id}`,{
            name:encrypted("Covered collection edit"),externalId:null,groups:[{...collection,id:group.id}],
            users:[{...collection,id:bobMember}],
        });
        await phone.ok("PUT",`/api/organizations/${org.id}/users/${bobMember}`,{
            type:2,collections:[collection],groups:[group.id],permissions:{},
        });
        const extra=await phone.ok("POST",`/api/organizations/${org.id}/collections`,{
            name:encrypted("Covered bulk destination"),externalId:null,groups:[],users:[{...collection,id:bobMember}],
        });
        await phone.ok("POST","/api/ciphers/bulk-collections",{
            organizationId:org.id,cipherIds:[owned.id],collectionIds:[extra.id],removeCollections:false,
        });
        await phone.ok("POST","/api/ciphers/bulk-shared-folders",{
            organizationId:org.id,cipherIds:[owned.id],sharedFolderIds:[extra.id],removeSharedFolders:true,
        });
    }
    const shared = await phone.ok("POST", "/api/ciphers/create", {
        cipher: note("shared note", org.id), collectionIds: [collection.id],
    });
    remember(shared.id, "organization cipher");
    const sharedEvent = await delivered("organization cipher create", orgUsers, 1, { id: shared.id });
    if (sockets) assert.ok(sharedEvent.Payload.RevisionDate > shared.revisionDate, "collection hint revision is newer than the cipher");
    const sharedEdit = await phone.ok("PUT", `/api/ciphers/${shared.id}`, note("shared edit", org.id));
    await delivered("organization cipher update", orgUsers, 0, { id: shared.id, revision: sharedEdit.revisionDate });
    await phone.ok("DELETE", `/api/ciphers/${shared.id}`);
    await delivered("organization cipher delete", orgUsers, 2, { id: shared.id, revision: sharedEdit.revisionDate });

    async function request(label) {
        const { status, body } = await recorder.call("requester", "POST", "/api/auth-requests", { json: {
            email: web.account.email, deviceIdentifier: web.id, publicKey: "a2V5", accessCode: "synthetic code", type: 0,
        } });
        assert.equal(status, 200);
        const id = remember(body.id, label);
        await delivered(`${label} created`, alice, 15, { id });
        return id;
    }
    const anonymous = (id, query) => Subscription.connect(t, listeners, `/notifications/anonymous-hub?${query}=${id}`, recoveryHints);
    const first = await request("approval A");
    const second = await request("approval B");
    const denied = await request("denied request");
    for (const [label, id, query] of [
        ["A first subscriber", first, "token"], ["A second subscriber", first, "Token"],
        ["B subscriber", second, "requestId"], ["denied subscriber", denied, "token"],
    ]) {
        if (sockets) watch(label, await anonymous(id, query));
    }
    for (const [label, id, subscribers] of [
        ["approval A", first, ["A first subscriber", "A second subscriber"]],
        ["approval B", second, ["B subscriber"]],
    ]) {
        approvalTimes.set(id,performance.now());
        await phone.ok("PUT", `/api/auth-requests/${id}`, {
            deviceIdentifier: phone.id, key: encrypted("approval key"), masterPasswordHash: null, requestApproved: true,
        });
        await delivered(`${label} authenticated response`, alice, 16, { id });
        await delivered(`${label} anonymous response`, subscribers, 16, { id });
        // Reconnecting after the response can recover from the authoritative API.
        const { status, body } = await recorder.call("requester", "GET", `/api/auth-requests/${id}/response?code=synthetic%20code`);
        assert.equal(status, 200);
        assert.equal(body.requestApproved, true);
    }
    const denial = await phone.ok("PUT", `/api/auth-requests/${denied}`, {
        deviceIdentifier: phone.id, key: encrypted("unused key"), requestApproved: false,
    });
    assert.equal(denial.requestApproved, false);

    // With a second standalone process on the same database, use a peer-origin write as a barrier and a positive
    // control. The peer sees the committed data but does not get the origin process's socket update or send its push.
    if (push) {
        const peer = await push.startPeer();
        const peerDevice = new Recorder(peer).device(web.account, "peer");
        remember(peerDevice.id, "peer web");
        webActors.set(peerDevice.id, "peer web");
        assert.equal((await peerDevice.login()).status, 200);
        if (sockets) watch("peer", await peerDevice.hub(t), peerDevice);
        const fromOrigin = await web.ok("POST", "/api/folders", name("origin probe"));
        remember(fromOrigin.id, "origin probe");
        assert.equal((await peerDevice.ok("GET", `/api/folders/${fromOrigin.id}`)).id, fromOrigin.id);
        const fromPeer = await peerDevice.ok("POST", "/api/folders", name("peer probe"));
        remember(fromPeer.id, "peer probe");
        if (sockets) {
            const peerEvent = event(await hubs.get("peer").hub.next());
            assert.equal(peerEvent.Payload.Id, fromPeer.id, "peer sees only its own write");
            assert.equal(peerEvent.ContextId, peerDevice.id);
            const originEvent = await Promise.all(alice.map(async (key) => event(await hubs.get(key).hub.next())));
            for (const update of originEvent) assert.equal(update.Payload.Id, fromOrigin.id);
            pushEvents.push({ process: "origin", update: originEvent[0] }, { process: "peer", update: peerEvent });
        }
    }

    await marker(outsider, ["outsider"], "outsider barrier");
    await marker(restricted, ["restricted"], "restricted member barrier");
    await marker(phone, alice, "alice barrier");
    await marker(member, bob, "bob barrier");

    const kdf = { kdfType: 0, iterations: 600_000 };
    const { data: outsiderFolders } = await outsider.ok("GET", "/api/folders");
    const { publicKey } = await outsider.ok("GET", "/api/accounts/keys");
    await outsider.ok("POST", "/api/accounts/key-management/rotate-user-keys", {
        wrappedAccountCryptographicState: {
            publicKeyEncryptionKeyPair: { publicKey, wrappedPrivateKey: "7.c3ludGhldGlj", signedPublicKey: "synthetic" },
            signatureKeyPair: { signatureAlgorithm: "ed25519", wrappedSigningKey: "7.c3ludGhldGlj", verifyingKey: "synthetic" },
            securityState: { securityState: "synthetic", securityVersion: 1 },
        },
        unlockData: {
            emergencyAccessUnlockData: [], organizationAccountRecoveryUnlockData: [], passkeyUnlockData: [],
            deviceKeyUnlockData: [], v2UpgradeToken: { wrappedUserKey1: "synthetic", wrappedUserKey2: "synthetic" },
        },
        accountData: { ciphers: [], folders: outsiderFolders.map(({ id }) => ({ id, ...name("rotated folder") })), sends: [] },
        unlockMethodData: {
            unlockMethod: 1,
            masterPasswordUnlockData: { kdf, salt: outsider.account.email, masterKeyWrappedUserKey: encrypted("upgraded user key") },
        },
    });
    await delivered("key upgrade logout", ["outsider"], 11);
    if (recoveryHints) {
        const minimum=await phone.ok("GET","/api/accounts/revision-date")+1;
        for (const key of alice) hubs.get(key).hub.expectRecovery("KDF change withholds its two-frame edge",minimum);
    }
    await phone.ok("POST", "/api/accounts/kdf", {
        authenticationData: { kdf, salt: web.account.email, masterPasswordAuthenticationHash: PASSWORD_HASH },
        unlockData: { kdf, salt: web.account.email, masterKeyWrappedUserKey: encrypted("KDF key") },
        masterPasswordHash: PASSWORD_HASH,
    });
    await delivered("KDF logout", alice, 11);
    await checkUserRevision(web, await delivered("KDF settings refresh after logout", alice, 10));
    const newPasswordHash = Buffer.from("new synthetic password hash").toString("base64");
    await phone.ok("POST", "/api/accounts/password", {
        masterPasswordHash: PASSWORD_HASH,
        newMasterPasswordHash: newPasswordHash,
        key: encrypted("password key"),
    });
    const actorLogout = await delivered("logout with actor", alice, 11);
    if (sockets) assert.equal(actorLogout.Payload.UserId, aliceId);
    assert.equal((await web.login(newPasswordHash)).status, 200);
    await marker(web, alice, "alice barrier after password logout");
    await member.ok("POST", "/api/accounts/security-stamp", { masterPasswordHash: PASSWORD_HASH });
    const allSessionsLogout = await delivered("logout on all devices", bob, 11);
    if (sockets) assert.equal(allSessionsLogout.Payload.UserId, bobId);
    assert.equal((await bobPhone.call("GET", "/api/accounts/profile")).status, 401);
    assert.equal((await member.login()).status, 200);
    await marker(member, bob, "bob barrier after session revocation");
    if (push) {
        assert.equal((await bobPhone.login(PASSWORD_HASH, "0")).status, 200);
        await registerPush("bob Android after revocation", bobPhone, "0");
    }
    if (recoveryHints) for (const key of bob) hubs.get(key).hub.expectRecovery("deleted account has no revision row",0);
    await member.ok("DELETE", "/api/accounts", { masterPasswordHash: PASSWORD_HASH });
    const deletionLogout = await delivered("account deletion logout", bob, 11);
    if (sockets) assert.equal(deletionLogout.Payload.UserId, bobId);

    if (sockets) {
        if (recoveryHints) {
            assert.equal(typeof requestComparison,"function");
            await requestComparison();
            await until("exact KDF/deletion recovery counts on both replicas",async()=>{
                for (const {hub} of hubs.values()) await hub.assertQuiet("comparison control");
                return [...alice,...bob].every((key)=>hubs.get(key).hub.vaultRecoveries.size===listeners.length);
            },10_000);
            for (const [key,{hub}] of hubs) {
                assert.equal(hub.vaultRecoveries.size,[...alice,...bob].includes(key)?listeners.length:0,`${key}: exact named recovery causes`);
            }
        }
        const ping = Buffer.from("029106", "hex");
        await Promise.all([...hubs].map(async ([label, { hub }]) => {
            hub.sendFrame(ping);
            const reply = await hub.nextFrame(`${label} receives the keep-alive echo`, 2_000);
            assert.deepEqual(reply, ping, `${label} receives the keep-alive echo before any extra update`);
        }));
        const quietUntil = performance.now() + 250;
        await until("all sockets stay quiet after their final marker", async () => {
            for (const [label, { hub }] of hubs) {
                if (recoveryHints) await hub.assertQuiet(label);
                else assert.equal(hub.hasPendingFrame, false, `${label} got an extra frame`);
            }
            return performance.now() >= quietUntil;
        }, 1_000);
        if (recoveryHints) t.diagnostic(`Validated ${[...hubs.values()].reduce((n, { hub }) => n + hub.recoveries, 0)} additional HA recovery hints`);
        if (recoveryHints && paceWritesMs) {
            assert.ok(performance.now() - liveSince >= 92_000, "healthy route matrix spans four maximum comparison periods");
            t.diagnostic(`Healthy route matrix held the same sockets for ${((performance.now()-liveSince)/1_000).toFixed(3)}s`);
        }
    }

    if (!push) {
        matchesExpected(t, "bus-01.wire", { handshake: { opcode: "binary", hex: HANDSHAKE }, steps });
    } else {
        const receipts = await push.collect(31);
        // Even web logins get a distinct push UUID. They never register, so bind their IDs from the first
        // submission for each known actor. The snapshot requires reuse of the same ID for later submissions.
        for (const [id, label] of webActors) {
            const receipt = receipts.submissions.find(({ body }) => body.identifier === id);
            remember(receipt?.body.deviceId, `${label} push ID`);
        }
        // Compare timestamps before masking. In particular, a duplicate trash push must not stand in for restore.
        for (const { process, body } of receipts.submissions) {
            const date = body.payload.revisionDate ?? body.payload.date;
            if (!sockets || !date) continue;
            const match = pushEvents.findIndex(({ process: sender, update: { Type, Payload } }) =>
                sender === process && Type === body.type && Payload.UserId === body.userId &&
                Payload.Id === body.payload.id && (Payload.RevisionDate ?? Payload.Date) === date);
            assert.ok(match >= 0, `Push type ${body.type} from ${process} has no matching socket revision`);
            pushEvents.splice(match, 1);
        }
        receipts.identity.sort();
        receipts.submissions = normalize(receipts.submissions).sort((left, right) =>
            JSON.stringify(left).localeCompare(JSON.stringify(right), "en"));
        const recorded = normalize(receipts);
        if (sockets) {
            matchesExpected(t, "bus-01.push", recorded);
        } else {
            const enabled = JSON.parse(readFileSync(new URL("./expected/bus-01.push.json", import.meta.url), "utf8"));
            assert.deepEqual(recorded, enabled, "both WebSocket settings produce the same relay submissions");
        }
    }
}

export const pushSkip = EXTERNAL_URL ? "requires a controlled push server" :
    process.platform !== "linux" ? "requires process-local TLS root trust on Linux" : false;

export async function exercisePush(t, sockets) {
    const instances = [];
    t.after(() => Promise.all(instances.map((instance) => instance.stop())));
    const relay = await startRelay(t);
    const env = {
        DATABASE_URL: process.env.VW_BASELINE_DATABASE_URL ?? `sqlite://${join(relay.directory, "db.sqlite3")}`,
        JOB_POLL_INTERVAL_MS: "0",
    };
    async function processServer(label) {
        const instance = await Server.start({ ...env, ...relay.config(label), ...(sockets ? {} : { ENABLE_WEBSOCKET: "false" }) });
        instances.push(instance);
        return instance;
    }
    const origin = await processServer("origin");
    await exercise(t, origin, { ...relay, startPeer: () => processServer("peer") }, { sockets });
}
