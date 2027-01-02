// A client that encrypts for real, for the tests that have to know which key each item is under. It uses the formats of
// the Bitwarden clients for everything under a v1 user key: AES-256-CBC with HMAC-SHA256 ("2."), and RSA-2048-OAEP with
// SHA-1 ("4."). A v2 user key wraps the account keys as COSE messages ("7.") whose cipher Node.js doesn't have, so there
// the same encryption as for "2." is in another envelope: the server doesn't look into either.
//
// `snapshot()` is what a client sees after it logs in from scratch: it decrypts everything that is stored, with the key
// that the password gives, and throws if anything doesn't open.

import assert from "node:assert/strict";
import {
    constants, createCipheriv, createDecipheriv, createHash, createHmac, createPrivateKey, createPublicKey,
    generateKeyPairSync, hkdfSync, privateDecrypt, publicEncrypt, randomBytes, timingSafeEqual,
} from "node:crypto";

import { Authenticator } from "./authenticators.mjs";
import { sql } from "./database.mjs";
import { PASSWORD_HASH } from "./lib.mjs";

const KDF = { kdfType: 0, iterations: 600_000 };
const b64 = (bytes) => bytes.toString("base64");
const unb64 = (text) => Buffer.from(text, "base64");

export const newKey = () => randomBytes(64);

export function seal(key, plain, type = "2") {
    const iv = randomBytes(16);
    const cipher = createCipheriv("aes-256-cbc", key.subarray(0, 32), iv);
    const ct = Buffer.concat([cipher.update(plain), cipher.final()]);
    const mac = createHmac("sha256", key.subarray(32)).update(iv).update(ct).digest();
    return type === "7" ? `7.${b64(Buffer.concat([iv, mac, ct]))}` : `2.${[iv, ct, mac].map(b64).join("|")}`;
}

export function open(key, sealed) {
    const [type, body] = sealed.split(".");
    let [iv, ct, mac] = body.split("|").map(unb64);
    if (type === "7") {
        const all = iv;
        [iv, mac, ct] = [all.subarray(0, 16), all.subarray(16, 48), all.subarray(48)];
    }
    const expected = createHmac("sha256", key.subarray(32)).update(iv).update(ct).digest();
    if (!timingSafeEqual(mac, expected)) throw new Error("It is encrypted with another key");
    const decipher = createDecipheriv("aes-256-cbc", key.subarray(0, 32), iv);
    return Buffer.concat([decipher.update(ct), decipher.final()]);
}

const text = (key, sealed) => (sealed === null || sealed === undefined ? sealed : open(key, sealed).toString());

const OAEP = { padding: constants.RSA_PKCS1_OAEP_PADDING, oaepHash: "sha1" };
function keyPair() {
    const { publicKey, privateKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    return {
        public: b64(publicKey.export({ type: "spki", format: "der" })),
        private: privateKey.export({ type: "pkcs8", format: "der" }),
    };
}
const share = (publicKey, secret) =>
    `4.${b64(publicEncrypt({ key: createPublicKey({ key: unb64(publicKey), type: "spki", format: "der" }), ...OAEP }, secret))}`;
const unshare = (privateKey, shared) =>
    privateDecrypt({ key: createPrivateKey({ key: privateKey, type: "pkcs8", format: "der" }), ...OAEP }, unb64(shared.slice(2)));

// What the password gives, not as slow as for real: the hash that the server gets, and the key that wraps the user key
const passwordHash = (password) => createHash("sha256").update(`hash of ${password}`).digest("base64");
const derive = (secret, salt, info) => Buffer.from(hkdfSync("sha256", secret, salt, info, 64));
const masterKey = (password, email) => derive(password, email, "master key");
const sendKey = (secret) => derive(secret, "bitwarden-send", "send");

const PASSWORD = "first password";

export class Vault {
    password = PASSWORD;
    userKey = newKey();
    keys = keyPair();
    isMember = true;
    #collectionId;
    #reader;

    constructor(device) {
        this.device = device;
        this.recorder = device.recorder;
        this.email = device.account.email;
    }

    // An account of its own, with one or more of everything that a user key protects
    static async create(recorder, name) {
        const vault = new Vault(recorder.device(recorder.account(name), "first"));
        await vault.#register();
        await vault.#fill();
        return vault;
    }

    async #register() {
        const { device, email, password, userKey, keys } = this;
        const emailVerificationToken = await device.ok("POST", "/identity/accounts/register/send-verification-email", {
            ...{ email, name: device.account.name },
        });
        await device.ok("POST", "/identity/accounts/register/finish", {
            ...{ email, emailVerificationToken, masterPasswordHint: null },
            userAsymmetricKeys: { publicKey: keys.public, encryptedPrivateKey: seal(userKey, keys.private) },
            masterPasswordAuthentication: { kdf: KDF, salt: email, masterPasswordAuthenticationHash: passwordHash(password) },
            masterPasswordUnlock: { kdf: KDF, salt: email, masterKeyWrappedUserKey: seal(masterKey(password, email), userKey) },
        });
        assert.equal((await device.login(passwordHash(password))).status, 200);
        this.id = (await device.ok("GET", "/api/accounts/profile")).id;
    }

    async #fill() {
        const { device, recorder, userKey } = this;
        const folders = [];
        for (const name of ["folder one", "folder two"]) folders.push(await this.addFolder(name));
        const plain = await this.addItem("plain item", { folderId: folders[0].id, favorite: true });
        const keyed = await this.addItem("item with its own key", { itemKey: newKey(), folderId: folders[1].id });
        await this.addItem("item in the trash");
        for (const item of [plain, keyed]) await this.addAttachment(item);
        await device.ok("PUT", `/api/ciphers/${(await this.itemNamed("item in the trash")).id}/delete`);
        await this.addSend("first Send");
        await this.addSend("second Send");

        // A trusted device, a passkey, an emergency contact and an organization, which all have the user key
        this.deviceKey = newKey();
        this.deviceKeys = keyPair();
        this.isTrusted = true;
        await device.ok("PUT", `/api/devices/${device.id}/keys`, this.trust(userKey));
        this.passkeyKeys = keyPair();
        await this.addPasskey();
        this.contact = await otherAccount(recorder, `${device.account.name}-contact`);
        await this.addContact();

        const owner = await otherAccount(recorder, `${device.account.name}-owner`);
        this.organizationKeys = keyPair();
        const organization = await owner.device.ok("POST", "/api/organizations", {
            ...{ name: "Synthetic organization", billingEmail: owner.email, planType: 0 },
            ...{ collectionName: seal(newKey(), "collection"), key: share(owner.keys.public, newKey()) },
            keys: { publicKey: this.organizationKeys.public, encryptedPrivateKey: seal(newKey(), this.organizationKeys.private) },
        });
        this.organizationId = organization.id;
        this.owner = owner;
        const path = `/api/organizations/${organization.id}`;
        for (const type of [3, 8]) await owner.device.ok("PUT", `${path}/policies/${type}`, { policy: { enabled: true, data: null } });
        await owner.device.ok("POST", `${path}/users/invite`, {
            ...{ emails: [this.email], type: 2, groups: [], collections: [], permissions: {} },
        });
        const { data: members } = await owner.device.ok("GET", `${path}/users`);
        this.membershipId = members.find(({ email }) => email === this.email).id;
        await owner.device.ok("POST", `${path}/users/${this.membershipId}/confirm`, { key: share(this.keys.public, newKey()) });
        // Like the enrollment itself, which takes a server that can send mail. Members join without an invitation by mail on
        // one that can't.
        const key = share(this.organizationKeys.public, userKey);
        await sql(recorder.server, `UPDATE users_organizations SET reset_password_key = '${key}' WHERE uuid = '${this.membershipId}'`);
    }

    // The other sessions of the account use the same keys. `recorder` can be that of another server on the same database.
    async session(name, recorder = this.recorder) {
        const device = recorder.device(this.device.account, name);
        assert.equal((await device.login(passwordHash(this.password))).status, 200);
        return device;
    }

    get masterPasswordHash() {
        return passwordHash(this.password);
    }

    folderData(name, key = this.userKey) {
        return { name: seal(key, name) };
    }

    itemData(name, { itemKey, key = this.userKey, ...extra } = {}) {
        const content = itemKey ?? key;
        return {
            ...{ type: 1, favorite: false, name: seal(content, name), notes: seal(content, `notes of ${name}`) },
            login: { username: seal(content, `user of ${name}`), password: seal(content, `password of ${name}`) },
            ...(itemKey && { key: seal(key, itemKey) }),
            ...extra,
        };
    }

    sendData(name, key = this.userKey) {
        const secret = randomBytes(16);
        return {
            ...{ type: 0, authType: 2, disabled: false, deletionDate: this.recorder.inOneWeek.toISOString() },
            ...{ key: seal(key, secret), name: seal(sendKey(secret), name) },
            text: { text: seal(sendKey(secret), `text of ${name}`), hidden: false },
        };
    }

    addFolder(name, device = this.device) {
        return device.ok("POST", "/api/folders", this.folderData(name));
    }

    addItem(name, options, device = this.device) {
        return device.ok("POST", "/api/ciphers", this.itemData(name, options));
    }

    addSend(name, device = this.device) {
        return device.ok("POST", "/api/sends", this.sendData(name));
    }

    async addAttachment(item) {
        const content = item.key ? open(this.userKey, item.key) : this.userKey;
        const { attachmentId } = await this.device.ok("POST", `/api/ciphers/${item.id}/attachment/v2`, {
            ...{ key: seal(content, newKey()), fileName: seal(content, "file.txt"), fileSize: 4 },
        });
        const { status } = await this.device.upload(`/api/ciphers/${item.id}/attachment/${attachmentId}`, "file", "file");
        assert.equal(status, 200);
    }

    // The server must not send mail, as the contact had to accept then
    async addContact() {
        const { device, contact } = this;
        await device.ok("POST", "/api/emergency-access/invite", { email: contact.email, type: 1, waitTimeDays: 7 });
        const { data } = await device.ok("GET", "/api/emergency-access/trusted");
        this.contactId = data[0].id;
        await device.ok("POST", `/api/emergency-access/${this.contactId}/confirm`, { key: this.keyForContact() });
    }

    async addPasskey() {
        const { device, passkeyKeys, userKey } = this;
        const secret = { masterPasswordHash: this.masterPasswordHash };
        const { options, token } = await device.ok("POST", "/api/webauthn/attestation-options", secret);
        this.authenticator = new Authenticator("http://localhost");
        const deviceResponse = this.authenticator.register(options);
        await device.ok("POST", "/api/webauthn", {
            ...{ deviceResponse, name: "passkey", token, supportsPrf: true },
            encryptedUserKey: share(passkeyKeys.public, userKey),
            encryptedPublicKey: seal(userKey, passkeyKeys.public),
            encryptedPrivateKey: seal(newKey(), passkeyKeys.private),
        });
        this.passkeyId = (await device.ok("GET", "/api/webauthn")).data[0].id;
    }

    // What a trusted device has: the user key for the key pair of the device
    trust(key, { deviceKey, deviceKeys } = this) {
        return {
            encryptedUserKey: share(deviceKeys.public, key),
            encryptedPublicKey: seal(key, deviceKeys.public),
            encryptedPrivateKey: seal(deviceKey, deviceKeys.private),
        };
    }

    // A request that trusts the device again, with another key pair
    trustAgain(device) {
        const next = { deviceKey: newKey(), deviceKeys: keyPair(), isTrusted: true };
        const body = this.trust(this.userKey, next);
        return Object.assign(
            () => device.call("PUT", `/api/devices/${this.device.id}/keys`, body, { token: this.device.token }),
            { done: () => void Object.assign(this, next) },
        );
    }

    untrust(device) {
        return Object.assign(
            () => device.call("POST", "/api/devices/untrust", { devices: [this.device.id] }),
            { done: () => void (this.isTrusted = false) },
        );
    }

    // A change of the membership by the owner of the organization, which gives access to its collection
    async memberChange() {
        const { data: [{ id }] } = await this.owner.device.ok("GET", `/api/organizations/${this.organizationId}/collections`);
        const body = {
            ...{ type: 2, groups: [], permissions: {} },
            collections: [{ id, readOnly: false, hidePasswords: false, manage: false }],
        };
        const path = `/api/organizations/${this.organizationId}/users/${this.membershipId}`;
        return Object.assign((device = this.owner.device) => device.call("PUT", path, body), { collectionId: id });
    }

    // A collection of the organization that the account can write to
    async collection() {
        if (!this.#collectionId) {
            const change = await this.memberChange();
            assert.equal((await change()).status, 200);
            this.#collectionId = change.collectionId;
        }
        return this.#collectionId;
    }

    // What is in an item of the organization is under a key that the account has nothing to do with
    sharedItemData(name, extra) {
        return { ...this.itemData(name, { key: newKey() }), organizationId: this.organizationId, ...extra };
    }

    async addSharedItem(name, extra) {
        const body = { cipher: this.sharedItemData(name, extra), collectionIds: [await this.collection()] };
        return this.owner.device.ok("POST", "/api/ciphers/create", body);
    }

    // The administrators of the organization can recover the account
    enroll(device = this.device, key = this.userKey) {
        return device.call("PUT", `/api/organizations/${this.organizationId}/users/${this.id}/reset-password-enrollment`, {
            ...{ resetPasswordKey: share(this.organizationKeys.public, key), masterPasswordHash: this.masterPasswordHash },
        });
    }

    // Without the items of organizations, which are under the key of those
    async sync(device = this.device) {
        const { ciphers, ...rest } = await device.ok("GET", "/api/sync?excludeDomains=true");
        return { ...rest, ciphers: ciphers.filter(({ organizationId }) => !organizationId) };
    }

    async itemNamed(name, device) {
        return (await this.sync(device)).ciphers.find((cipher) => {
            const key = cipher.key ? open(this.userKey, cipher.key) : this.userKey;
            return text(key, cipher.name) === name;
        });
    }

    // The body of a rotation: everything that `device` syncs, decrypted with the current key and encrypted with `next`.
    // An upgrade to v2 has a token for the organization, and leaves the key that it has.
    async #rotationData(device, next, type, isUpgrade = false) {
        const old = this.userKey;
        const again = (sealed) => (sealed === null ? null : seal(next, open(old, sealed)));
        const { folders, ciphers, sends } = await this.sync(device);
        const rotatedCipher = (cipher) => {
            const key = cipher.key ? open(old, cipher.key) : old;
            const to = cipher.key ? key : next;
            const move = (sealed) => (sealed === null || sealed === undefined ? null : seal(to, open(key, sealed)));
            return {
                ...{ id: cipher.id, type: 1, favorite: cipher.favorite, folderId: cipher.folderId },
                ...{ lastKnownRevisionDate: cipher.revisionDate, key: cipher.key ? seal(next, key) : null },
                ...{ name: move(cipher.name), notes: move(cipher.notes) },
                login: { username: move(cipher.login.username), password: move(cipher.login.password) },
                attachments2: Object.fromEntries(
                    (cipher.attachments ?? []).map((a) => [a.id, { fileName: move(a.fileName), key: move(a.key) }]),
                ),
            };
        };
        return {
            accountData: {
                folders: folders.map(({ id, name }) => ({ id, name: again(name) })),
                sends: sends.map(({ id, key, name, text, deletionDate }) => ({
                    ...{ id, type: 0, authType: 2, disabled: false, deletionDate, key: again(key), name, text },
                })),
                ciphers: ciphers.map(rotatedCipher),
            },
            unlockData: {
                emergencyAccessUnlockData: this.contactId
                    ? [{ id: this.contactId, waitTimeDays: 7, type: 1, keyEncrypted: share(this.contact.keys.public, next) }]
                    : [],
                organizationAccountRecoveryUnlockData: [
                    {
                        organizationId: this.organizationId,
                        resetPasswordKey: isUpgrade ? null : share(this.organizationKeys.public, next),
                    },
                ],
                passkeyUnlockData: this.passkeyId ? [{
                    ...{ id: this.passkeyId, encryptedUserKey: share(this.passkeyKeys.public, next) },
                    encryptedPublicKey: seal(next, this.passkeyKeys.public),
                }] : [],
                deviceKeyUnlockData: this.isTrusted ? [{ deviceId: this.device.id, ...this.trust(next) }] : [],
                v2UpgradeToken: null,
            },
            privateKey: seal(next, this.keys.private, type),
        };
    }

    // A rotation with a new password, as `/rotate-user-account-keys` takes it. `send()` sends the same request each
    // time. Once it is known to be stored, `done()` makes its keys those of this vault.
    async passwordRotation(device = this.device, password = `password ${randomBytes(4).toString("hex")}`) {
        const next = newKey();
        const { accountData, unlockData, privateKey } = await this.#rotationData(device, next, "2");
        const { email } = this;
        const body = {
            oldMasterKeyAuthenticationHash: this.masterPasswordHash,
            accountUnlockData: {
                masterPasswordUnlockData: {
                    ...{ kdfType: 0, kdfIterations: KDF.iterations, email, masterPasswordSalt: email, masterPasswordHint: null },
                    masterKeyAuthenticationHash: passwordHash(password),
                    masterKeyEncryptedUserKey: seal(masterKey(password, email), next),
                },
                ...unlockData,
            },
            accountKeys: { userKeyEncryptedAccountPrivateKey: privateKey, accountPublicKey: this.keys.public },
            accountData,
        };
        return this.#rotation(device, "rotate-user-account-keys", body, next, password);
    }

    // A rotation that keeps the password, as `/rotate-user-keys` takes it. It is the upgrade of a v1 account to v2 or,
    // if it already is one, a rotation of its v2 key.
    async keyRotation(device = this.device) {
        const next = newKey();
        const { accountData, unlockData, privateKey } = await this.#rotationData(device, next, "7", !this.isV2);
        this.signingKey ??= randomBytes(32);
        const signature = { signatureAlgorithm: "ed25519", verifyingKey: "synthetic verifying key" };
        unlockData.v2UpgradeToken = {
            wrappedUserKey1: seal(next, this.userKey, "7"),
            wrappedUserKey2: seal(this.userKey, next),
        };
        const body = {
            wrappedAccountCryptographicState: {
                publicKeyEncryptionKeyPair: {
                    ...{ publicKey: this.keys.public, wrappedPrivateKey: privateKey, signedPublicKey: "synthetic" },
                },
                signatureKeyPair: { ...signature, wrappedSigningKey: seal(next, this.signingKey, "7") },
                securityState: { securityState: "synthetic state", securityVersion: 2 },
            },
            ...{ unlockData, accountData },
            unlockMethodData: {
                unlockMethod: 1,
                masterPasswordUnlockData: {
                    ...{ kdf: KDF, salt: this.email },
                    masterKeyWrappedUserKey: seal(masterKey(this.password, this.email), next),
                },
            },
        };
        return this.#rotation(device, "rotate-user-keys", body, next);
    }

    #rotation(device, endpoint, body, userKey, password = this.password) {
        return {
            ...{ body, userKey, password },
            send: (from = device) => from.call("POST", `/api/accounts/key-management/${endpoint}`, body),
            done: () => {
                Object.assign(this, { userKey, password });
                if (endpoint === "rotate-user-keys") this.isV2 = true;
            },
        };
    }

    passwordChange(device, password) {
        const body = {
            ...{ masterPasswordHash: this.masterPasswordHash, masterPasswordHint: null },
            newMasterPasswordHash: passwordHash(password),
            key: seal(masterKey(password, this.email), this.userKey),
        };
        return {
            send: () => device.call("POST", "/api/accounts/password", body),
            done: () => void (this.password = password),
        };
    }

    sealed(plain) {
        return seal(this.userKey, plain);
    }

    keyForContact() {
        return share(this.contact.keys.public, this.userKey);
    }

    // A request that replaces the keys of the passkey with another pair, once the passkey has confirmed it
    async passkeyUpdate(device) {
        const passkeyKeys = keyPair();
        const secret = { masterPasswordHash: this.masterPasswordHash };
        const { options, token } = await device.ok("POST", "/api/webauthn/assertion-options", secret);
        const body = {
            ...{ token, deviceResponse: this.authenticator.sign(options) },
            encryptedUserKey: share(passkeyKeys.public, this.userKey),
            encryptedPublicKey: seal(this.userKey, passkeyKeys.public),
            encryptedPrivateKey: seal(newKey(), passkeyKeys.private),
        };
        return Object.assign(() => device.call("PUT", "/api/webauthn", body), { done: () => void (this.passkeyKeys = passkeyKeys) });
    }

    // A device without a session asks for the user key, and the request of `device` that approves it. `received()` is what
    // the one that asked gets.
    async approval(device) {
        const { public: publicKey, private: privateKey } = keyPair();
        const accessCode = "synthetic code";
        const asks = (method, path, json) => this.recorder.call("requester", method, `/api/auth-requests${path}`, { json });
        const { status, body } = await asks("POST", "", {
            ...{ email: this.email, deviceIdentifier: this.device.id, publicKey, accessCode, type: 0 },
        });
        assert.equal(status, 200);
        const answer = { deviceIdentifier: device.id, key: share(publicKey, this.userKey), masterPasswordHash: null, requestApproved: true };
        return Object.assign(() => device.call("PUT", `/api/auth-requests/${body.id}`, answer), {
            received: async () => {
                const { body: response } = await asks("GET", `/${body.id}/response?code=${encodeURIComponent(accessCode)}`);
                return { approved: response.requestApproved, userKey: response.key && unshare(privateKey, response.key).toString("hex") };
            },
        });
    }

    // The content of the vault as a client finds it that only has one of `passwords`. Everything has to open with the
    // one user key that the password gives, including what others have to open with it.
    async snapshot(passwords = [this.password]) {
        const client = (this.#reader ??= this.recorder.device(this.device.account, "afterwards"));
        let password;
        for (const candidate of passwords) {
            if ((await client.login(passwordHash(candidate))).status === 200) password = candidate;
        }
        assert.ok(password, "none of the passwords is the current one");
        const { profile, folders, ciphers, sends } = await this.sync(client);
        const userKey = open(masterKey(password, this.email), profile.key);
        const opens = (what, read) => {
            try {
                return read();
            } catch (error) {
                throw new Error(`${what} doesn't open with the current user key: ${error.message}`);
            }
        };
        const isUserKey = (what, privateKey, shared) =>
            assert.ok(opens(what, () => unshare(privateKey, shared)).equals(userKey), `${what} has another user key`);

        const account = profile.accountKeys.publicKeyEncryptionKeyPair;
        assert.ok(opens("the private key", () => open(userKey, account.wrappedPrivateKey)).equals(this.keys.private));
        assert.equal(account.publicKey, this.keys.public);
        if (profile.accountKeys.signatureKeyPair) {
            const { wrappedSigningKey } = profile.accountKeys.signatureKeyPair;
            assert.ok(opens("the signing key", () => open(userKey, wrappedSigningKey)).equals(this.signingKey));
        }

        const shared = await this.#sharedKeys();
        if (this.isTrusted) {
            const privateKey = opens("the private key of the device", () => open(this.deviceKey, shared["device private key"]));
            isUserKey("the trusted device", privateKey, shared["device user key"]);
            assert.equal(opens("the device public key", () => text(userKey, shared["device public key"])), this.deviceKeys.public);
        } else {
            for (const kind of ["user", "public", "private"]) assert.equal(shared[`device ${kind} key`], "", "the device is trusted");
        }
        if (this.passkeyId) {
            isUserKey("the passkey", this.passkeyKeys.private, shared["passkey user key"]);
            assert.equal(opens("the passkey public key", () => text(userKey, shared["passkey public key"])), this.passkeyKeys.public);
        }
        if (this.contactId) isUserKey("the emergency contact", this.contact.keys.private, shared["contact"]);
        if (shared["upgrade token"]) {
            // Who has the key from before the upgrade gets the current one with the token, and the other way around
            const previous = opens("the organization", () => unshare(this.organizationKeys.private, shared["organization"]));
            const token = JSON.parse(shared["upgrade token"]);
            assert.ok(open(previous, token.wrappedUserKey2).equals(userKey), "the upgrade token has another user key");
            assert.ok(opens("the upgrade token", () => open(userKey, token.wrappedUserKey1)).equals(previous));
            assert.equal(shared["organization upgrade token"], shared["upgrade token"]);
        } else if (this.isMember) {
            isUserKey("the organization", this.organizationKeys.private, shared["organization"]);
            assert.equal(shared["organization upgrade token"], "");
        }

        const content = {
            folders: Object.fromEntries(folders.map(({ id, name }) => [id, opens("a folder", () => text(userKey, name))])),
            items: Object.fromEntries(ciphers.map((cipher) => [cipher.id, opens("an item", () => {
                const key = cipher.key ? open(userKey, cipher.key) : userKey;
                return {
                    ...{ name: text(key, cipher.name), notes: text(key, cipher.notes), hasKey: Boolean(cipher.key) },
                    ...{ username: text(key, cipher.login.username), password: text(key, cipher.login.password) },
                    ...{ folder: cipher.folderId, favorite: cipher.favorite, trashed: Boolean(cipher.deletedDate) },
                    attachments: Object.fromEntries((cipher.attachments ?? []).map((a) => {
                        assert.equal(open(key, a.key).length, 64);
                        return [a.id, text(key, a.fileName)];
                    })),
                };
            })])),
            sends: Object.fromEntries(sends.map((send) => [send.id, opens("a Send", () => {
                const key = sendKey(open(userKey, send.key));
                return { name: text(key, send.name), text: text(key, send.text.text) };
            })])),
        };
        return { userKey: userKey.toString("hex"), password, content };
    }

    // What the server has for others than this account, which no single client can fetch. In one query, as each starts a
    // client in the container of the database.
    async #sharedKeys() {
        const columns = [
            ["device user key", "encrypted_user_key", `devices WHERE uuid = '${this.device.id}'`],
            ["device public key", "encrypted_public_key", `devices WHERE uuid = '${this.device.id}'`],
            ["device private key", "encrypted_private_key", `devices WHERE uuid = '${this.device.id}'`],
            ["passkey user key", "encrypted_user_key", `webauthn_credentials WHERE uuid = '${this.passkeyId}'`],
            ["passkey public key", "encrypted_public_key", `webauthn_credentials WHERE uuid = '${this.passkeyId}'`],
            ["contact", "key_encrypted", `emergency_access WHERE uuid = '${this.contactId}'`],
            ["organization", "reset_password_key", `users_organizations WHERE uuid = '${this.membershipId}'`],
            ["organization upgrade token", "v2_upgrade_token", `users_organizations WHERE uuid = '${this.membershipId}'`],
            ["upgrade token", "v2_upgrade_token", `users WHERE uuid = '${this.id}'`],
        ];
        const concat = (name, column) => process.env.VW_BASELINE_DATABASE_URL?.startsWith("mysql:")
            ? `CONCAT('${name}=', COALESCE(${column}, ''))`
            : `'${name}=' || COALESCE(${column}, '')`;
        const gone = [
            ...(this.isMember ? [] : ["organization", "organization upgrade token"]),
            ...(this.passkeyId ? [] : ["passkey user key", "passkey public key"]),
            ...(this.contactId ? [] : ["contact"]),
        ];
        const isThere = ([name]) => !gone.includes(name);
        const query = columns.filter(isThere).map(([name, column, from]) => `SELECT ${concat(name, column)} FROM ${from}`).join(" UNION ALL ");
        const rows = (await sql(this.recorder.server, query)).map((row) => {
            const at = row.indexOf("=");
            return [row.slice(0, at), row.slice(at + 1)];
        });
        assert.equal(rows.length, columns.filter(isThere).length);
        return Object.fromEntries(rows);
    }
}

// Someone else with real keys, who shares something with the account
async function otherAccount(recorder, name) {
    const device = recorder.device(recorder.account(name), "first");
    const keys = keyPair();
    const { email } = device.account;
    const emailVerificationToken = await device.ok("POST", "/identity/accounts/register/send-verification-email", { email, name });
    await device.ok("POST", "/identity/accounts/register/finish", {
        ...{ email, emailVerificationToken, masterPasswordHint: null },
        userAsymmetricKeys: { publicKey: keys.public, encryptedPrivateKey: seal(newKey(), keys.private) },
        masterPasswordAuthentication: { kdf: KDF, salt: email, masterPasswordAuthenticationHash: PASSWORD_HASH },
        masterPasswordUnlock: { kdf: KDF, salt: email, masterKeyWrappedUserKey: seal(newKey(), newKey()) },
    });
    assert.equal((await device.login()).status, 200);
    return { device, email, keys };
}
