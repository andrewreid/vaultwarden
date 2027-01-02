# DB-01 Consistency boundaries

Which statements each operation sends to the database and in which order, what is left when it stops between two of
them, and how many round trips it makes. Work package
[DB-01](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence#db-01-inventory-consistency-boundaries).

| | |
|---|---|
| Source | `42fab506`. The server is the one of FND-03, `main` has only gained tests and documents since |
| Status | This records and demonstrates. **Nothing is fixed here**, and the server, its configuration and its dependencies are unchanged |
| Measured | 2027-01-01, debug build, PostgreSQL of `playwright/docker-compose.yml`, on one machine |

**Current** below is the measured historical `42fab506` behavior, not a claim about later binaries. DB-04 commits revisions with data; [DB-06](DB-06-compound-mutations.md) supersedes the compound mutation, authorization-fence, Send count and post-commit byte-cleanup hazards below. The proxy interruption expectations now assert those boundaries. **Target** is what the owning package has to deliver,
and always names that package. Where no package names a hazard in its acceptance criteria, one is proposed here and
marked **owner to confirm**, see [gaps](#gaps-in-the-plan).

## Findings

In order of what is at stake.

| # | Hazard | Left behind today | Seen by the client | Target |
|---|---|---|---|---|
| 1 | Key rotation stops between its writes (`accounts.rs:1717-1902`) | Lost before the account is saved: every personal item, folder and Send of the request is under the new key, and **the key that the password unlocks is still the old one**. Every refresh token is replaced, except by an upgrade from version 1 to 2. Items of organizations aren't touched. [In detail](#what-a-rotation-leaves) | An error, then items that don't decrypt. Repeating the rotation needs the readable items, so it takes a client that still holds the new key, or a copy of it that was stored before the items: for a trusted device, a passkey, an emergency contact or the recovery by an organization | DB-05 |
| 2 | Another device writes an item during a rotation | One that it **adds** is under the old key for good, as the rotation only knows the items that it read at its start. Of one that it **edits**, the later write stays: the edit under the old key, or the rotation's copy, and then the edit is lost | Both requests succeed. One item doesn't decrypt, or is as it was before the edit | DB-05 |
| 3 | A failed query reads as "there is none" ([list](#errors-that-are-read-as-an-answer)) | A sync with status 200 whose items are in no folder, or which has no organizations or no favorites. The list of the folders themselves is another query, and that one does fail. An enabled organization policy that isn't enforced: a member without a second factor is restored | The client replaces its copy with the incomplete one | IAM-04, **owner to confirm** |
| 4 | A failed query in a guard or a refresh reads as bad credentials | In a guard, and at the first lookup of a refresh: nothing. When the refresh fails at the lookup of the user, the first write of the device is **already committed**, with a newer time of its last activity ([stages](#login-refresh-and-sync)) | 401 or `invalid_grant`. A client may take that for the end of its session, and log out | IAM-04 |
| 5 | An item is deleted while the connection is lost (`cipher.rs:605-620`) | The item stays. Its folder, favorite, collections, attachment rows **and files** are gone | An error, then an item without attachments. An organization's item without collections is only visible to those with access to all | DB-06, FIL-03 |
| 6 | An item is edited while the connection is lost (`ciphers.rs:655-771`) | The new attachment names and keys with the old item, or the new item without a folder or favorite | An error. Saving again repairs it, unless the client gives up. An attachment key that is wrapped with a new item key can't be opened | DB-06 |
| 7 | The revision is written apart from its data, and a failure is only logged (`user.rs:542-579`) | Stored changes that no client is told to fetch | 200, and other devices stay behind until something else moves the revision. Also for a **revoked member**, who gets no notification either | DB-04 |
| 8 | The revision is written before its data | A device that syncs in between has the old data and the new revision | It doesn't sync again | DB-04 |
| 9 | Change of the password or the address, security stamp, recovery by an organization, taking over an account: the sessions end before the account is saved (`accounts.rs:1040-1095`) | The old password and the old stamp. The refresh tokens are replaced, while **access tokens that were issued before are still accepted** until they expire. A recovery may have removed the second factor already | An error, and the other devices are told to log out | DB-05, **owner to confirm** |
| 10 | New organizations and the access to new or several collections are written one row at a time (`organizations.rs:209`, `:545`, `:620`), and so are deletes of a collection or a group. Updates of a collection, and creating or updating a group, are in a transaction already | An organization without members or collections, or a grant for some of the chosen members | An error. An organization without members can't be reached or removed by its creator | DB-06 |
| 11 | Listing one's emergency contacts while the lookup of a contact fails (`emergency_access.rs:89-103`) | **A failed read that writes**: every pending invitation of that address is deleted, also those of other accounts, and each of them gets a newer revision | 200 and a shorter list. The contact has to be invited again | IAM-04, **owner to confirm** |
| 12 | Effects that don't wait for the write. Removal of a member: event and notification before it. Confirmation: event and mail before it, and a notification also after it failed. Recovery by an organization: mail before it | A notification, an event or a mail about something that didn't happen. Emergency access is the other way around: it saves first, and when the mail fails the answer is an error about a change that is stored | Misleading, harmless to the data | DB-06, BUS-04 |
| 13 | Files and rows, [in detail](#files-and-rows): deleting a Send deletes the file first, deleting an attachment deletes the row first. An upload is stored without a mark that it is complete | A Send that is listed and has no file, or a file without a row | An error on download | FIL-03 |

Two measured results change FND-02. See [round trips](#round-trips):

- **An edit of a shared item writes to each recipient one by one, twice.** It makes 28 + 2 × E round trips for an owner,
  where E counts the recipients in two lists: members with access of their own, and members with access through a group.
  Who is in both counts twice. If each of the 500 members of S-large is in one of them, that is 1 028. With a
  synchronous standby 40 ms away, 3 + 2 × E of these wait for it.
- An import makes five round trips per item, not one. Sync makes two more than assumed.

## How the server writes

- **No transaction by default.** Each statement commits on its own. Only the operations [below](#transactions) have one.
- **Up to several connections per request, one after the other.** The `Headers` guard takes one and returns it
  (`src/auth.rs:703-740`), and then the handler takes one, which can be the same. So a sync and an edit take one twice.
  A login, a refresh and the revision date take one once: the first two have no such guard, and the last has no handler
  that needs one. The guards of an organization take one more (`src/auth.rs:812`, `:1028`, `:1132`). Each time the pool
  checks the connection with `SELECT 1`, which is a round trip.
- **Revisions.** `User::update_uuid_revision` (`user.rs:542`) sets `users.updated_at`. A failure is tried ten times,
  half a second apart, and then logged. `try_update_uuid_revision(s)` do the same and return `Ok`, whatever happened.
  `save()` and `delete()` of a model call it **before** they write, and most handlers call it again afterwards, to know
  whom to notify.
- **What stops an operation** is a failed statement, a lost connection, a panic, or the end of the process. A client
  that goes away doesn't: Rocket 0.5 runs each request as a task of its own. A dropped request rolls its open
  transaction back (`db/mod.rs:157-182`).
- **Clients** ask for the revision, and only sync when it is later than the time, by their own clock, at which their
  last sync started
  ([source](https://github.com/bitwarden/clients/blob/e1ebafd5dabb73fd26bf9c61dc512d414ed8ca80/libs/common/src/platform/sync/default-sync.service.ts#L260-L280)).
  A notification makes them fetch sooner. It can be lost, so the revision is what has to be right.

### Transactions

`DbConn::transaction()` (`db/mod.rs:363-400`) sends `BEGIN` (`BEGIN IMMEDIATE` on SQLite), the statements and `COMMIT`.
Revisions are collected meanwhile, each user once, and **written after the commit** in a transaction of their own. They
are dropped when the commit fails or its answer is lost, also if the database did commit. A loss of the process in
between loses them too.

| Operation | Where |
|---|---|
| Personal import | `ciphers.rs:943` |
| Collections of one item; each item of a share | `ciphers.rs:1292`, `:1620` |
| Organization import; collections of several items | `organizations.rs:2254`, `:2496` |
| Update of a collection; rows of an invitation; edit of a member; creation and update of a group | `organizations.rs:753`, `:1405`, `:1896`, `:3465` |
| Account recovery keys after an upgrade | `organizations.rs:3956` |
| Purge of an organization's vault | `cipher.rs:634` |
| Rows of a membership when it is deleted; the members' own collections | `organization.rs:1100-1157`, `collection.rs:552`. Transactions of Diesel instead of the helper |

## Operations

How to read the sequences: **R** is the `UPDATE users` of a revision. *Italic* is an effect outside of the database.
`[ ]` happens only under a condition. `{ }` is one transaction, everything else commits by itself. Reads that only check
access are left out where they have no part in a hazard; the complete lists, with them, are recorded in
[`expected/round-trips.*.json`](../../tools/standalone-baseline/expected). Severity is **high** when data is lost or
unreadable or access is wrong, **medium** when rows contradict each other but a repeat repairs them, **low** when
something is stale or misleading for a while. Events of an organization are only logged with `ORG_EVENTS_ENABLED`, and
their failures are ignored everywhere (`events.rs:337`, `:399`, `:434`).

Files are named without their folder: `src/api/core`, `src/api`, `src/db/models` or `src`. `emergency_access.rs` exists
twice, and means the handlers here and the model in the list of errors.

Every request to an endpoint with the `Headers` guard starts with `SELECT devices`, `SELECT users`, and for an
organization's routes `SELECT users_organizations`. Logins and the refresh have no such guard. Their own lookups, in
their own order, are in the table below.

### Login, refresh and sync

| Operation | Sequence |
|---|---|
| Password login (`identity.rs:404`) | `SELECT users` → [`UPDATE users`, new KDF] → `SELECT devices` → [`INSERT devices`, unknown device] → `SELECT twofactor` → `SELECT users_organizations` → [`UPDATE auth_requests`, marks it used] → [*mail, new device*] → [*push registration*] → `INSERT devices` → `SELECT org_policies`, `SELECT webauthn_credentials` → *tokens* |
| SSO login (`identity.rs:201`, `sso.rs:248`, `:326`) | `SELECT sso_auth` → *identity provider* → `INSERT sso_auth`, keeps its answer → `SELECT sso_users`, `SELECT users` → [`INSERT users`, new account] → `SELECT devices` → [`INSERT devices`, unknown device] → for an existing account: the second factor, [`INSERT users`, invited before] and [*mail, other address*] → `DELETE sso_auth` → [`INSERT sso_users`] → from the mail about a new device on, as above. When the provider reported an error: `DELETE sso_auth` and no more |
| Refresh (`auth.rs:1556`) | `SELECT devices` by refresh token → `INSERT devices` → `SELECT users` → [*identity provider*] → `INSERT devices` → *tokens* |
| Sync (`ciphers.rs:128`, `:2934`) | 21 reads and no write, each of its own moment: there is no snapshot. An account on version 2 of the encryption may read its signing key too (`user.rs:348`) |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Login, after `UPDATE auth_requests` | The approval is used and there is no session | Ask for another approval | Low | IAM-04 |
| SSO, after `INSERT users` or `INSERT devices`, before the code is deleted | A new account or device without a session. The code is still good, with the answer of the provider | Send the same code again | Low | IAM-04 |
| SSO, after `DELETE sso_auth` | The code is used and there is no session. Before `INSERT sso_users` a new account also isn't linked to the provider | Start the login again. It finds the account by its address | Low | IAM-04 |
| Login, after the mail | A mail about a login that didn't happen | None needed | Low | IAM-04 |
| Login, `SELECT devices` fails | The device counts as unknown and a new row replaces the stored one, with another refresh token | Its other session logs in again | Medium | IAM-04 |
| Refresh, `SELECT devices` or the first `INSERT devices` fails | Nothing. The answer is `invalid_grant`, for the `INSERT` after ten tries | **The client may log out** | High | IAM-04 |
| Refresh, `SELECT users` fails | The device has a newer time of its last activity. The answer is `invalid_grant` | **The client may log out** | High | IAM-04 |
| Refresh, the second `INSERT devices` fails | The same. The answer is a 400 too, but of the general kind and without `invalid_grant` | Refresh again: the refresh token is the same | Medium | IAM-04 |
| Any guard read fails | Nothing. The answer is 401 | **The client may log out** | High | IAM-04 |
| Sync, a read fails that defaults to nothing | Nothing. The answer is 200 and lacks organizations or collections, or which items are in a folder, favorites or archived | The next complete sync. Until then the client shows, and can edit, items without their folder | High | IAM-04, owner to confirm |
| Sync, another request writes in between | Nothing. Items and collections of different moments | The next revision, if it is later | Low | DB-04 |

Reading and refreshing are not free of writes. A refresh writes `devices` twice. `GET` routes that write are for AVL-01
to list completely. Those found here are:

- the start and the callback of an SSO login (`sso.rs:187`, `identity.rs:61-130`),
- **the list of one's emergency contacts** (`GET /api/emergency-access/trusted`, `emergency_access.rs:89-103`). For an
  invited contact without an account it deletes every pending invitation of that address, of all accounts, and moves the
  revision of each of those. That is meant as a cleanup, but a failed lookup looks the same as a missing account.

### Items

| Operation | Sequence |
|---|---|
| Create, edit (`ciphers.rs:655`) | `SELECT org_policies` → [per attachment: `SELECT`, `INSERT attachments`] → **R** → `INSERT ciphers` → **R** → `SELECT folders_ciphers` → [`DELETE folders_ciphers`] → [`INSERT folders_ciphers`] → `SELECT favorites` → [**R**, `INSERT` or `DELETE favorites`] → **R**, `DELETE` or `INSERT archives` → [*event*] → **R** → *notify* |
| Share (`ciphers.rs:1599`) | `{` `INSERT attachments`, `INSERT ciphers`, folder, favorite, archive, `INSERT ciphers_collections` `}` → **R** → *event*, *notify*. For several items, one such transaction after the other |
| Collections of an item (`ciphers.rs:1283`) | `{` `DELETE`, `INSERT ciphers_collections` `}` → **R** → *notify*, *event* |
| Move (`ciphers.rs:2366`) | per item: `SELECT folders_ciphers` → `DELETE` → `INSERT folders_ciphers`; then **R** → *notify* |
| Trash, restore (`ciphers.rs:2562`, `:2667`) | **R** → `INSERT ciphers` → for a single one **R**, *notify* → *event*. For several, *one notification for the acting user* at the end |
| Delete (`cipher.rs:605`) | **R** → **R** → `DELETE folders_ciphers` → `DELETE ciphers_collections` → per attachment: `DELETE attachments`, *delete file* → `DELETE favorites` → `DELETE archives` → `DELETE ciphers` → *notify* → *event* |
| Purge an organization (`cipher.rs:634`) | `{` the same per item, **with the files** `}` → **R** |
| Import (`ciphers.rs:923`) | `SELECT org_policies` → `{` `SELECT folders`, [`INSERT folders`], per item: `SELECT org_policies`, `INSERT ciphers`, `SELECT folders_ciphers`, [`INSERT`], `SELECT favorites`, `DELETE archives` `}` → **R** → *notify* |
| Organization import (`organizations.rs:2203`) | `{` [`INSERT collections`], per item as above, `INSERT ciphers_collections` `}` → **R**. Nobody is notified |
| Folder (`folders.rs:60`, `:71`, `:98`) | **R** → `INSERT folders` → *notify*. Delete: **R** → `DELETE folders_ciphers` → `DELETE folders` → *notify* |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Edit, before `INSERT ciphers` | The attachments have the new names and keys, the item is old. With a new item key, its attachments can't be opened | Save the same edit again. Without it, none | High | DB-06 |
| Edit, between `DELETE` and `INSERT folders_ciphers` | The new item in no folder | Save again | Medium | DB-06 |
| Edit, before favorite or archive | The new item, not a favorite, still archived | Save again | Low | DB-06 |
| Create, after `INSERT ciphers` | The item exists and the client got an error | A repeat adds a second one | Medium | DB-06 |
| Any, between **R** and the data | A newer revision for no change | One needless sync | Low | DB-04 |
| Any, another device syncs between **R** and the data | That device has the old data and doesn't sync again | The second **R** of an edit covers it. Folders, trash and restore of several, and moves have none | Medium | DB-04 |
| Import, share, collections: before `COMMIT` | Nothing | Repeat | None | At target |
| The same, after `COMMIT` and before **R** | Everything stored, the revision is old, and the client may have got an error | Other devices stay behind. A repeated import stores everything twice | Medium | DB-04 |
| Share or trash of several, between two items | Some are done | Repeat for the others | Medium | DB-06 has to choose: all, or a result per item |
| Move, between two items | Some are moved and the revision is old | Repeat | Medium | DB-04, DB-06 |
| Move, between `DELETE` and `INSERT` | One item in no folder | Repeat | Medium | DB-06 |
| Delete, at any statement | The item without what was deleted before. Files don't come back | Delete again. To keep it, none | High | DB-06, FIL-03 |
| Purge, rolled back after a file is deleted | Every item and every attachment row, some without a file | Purge again | High | FIL-03 |

Purging a personal vault, deleting an account (`user.rs:509`) and deleting an organization (`organization.rs:775`) run
these deletes one after the other, with no transaction around them. They can stop between two items, or with an account
that has lost a part of its vault. A repeat finishes it. The purge of the trash ignores errors (`cipher.rs:676`) and
tries again on its next run.

### Account keys and password

| Operation | Sequence |
|---|---|
| Rotation (`accounts.rs:1717`) | reads and checks → per folder: **R**, `INSERT folders` → per confirmed emergency contact: **R**, `INSERT emergency_access` → per organization with recovery: **R**, `INSERT users_organizations` → per passkey: `UPDATE webauthn_credentials` → per trusted device: `INSERT devices` → per Send: **R**, `INSERT sends` → per personal item: the sequence of an edit → all devices: `INSERT devices`, new refresh tokens, *not for an upgrade to version 2* → [`INSERT user_signature_key_pairs`] → `INSERT users`, the new account key → *log others out* |
| Password, email address (`accounts.rs:1040`, `:2077`) | [*event*] → all devices: `INSERT devices`, new refresh tokens → `INSERT users` → *log others out*, **also when that failed** |
| KDF (`accounts.rs:1200`) | `INSERT users` → *log out*, *notify*. The sessions stay, so this is one write |
| Security stamp (`accounts.rs:1987`) | `INSERT devices` → `INSERT users` → *log out* → `DELETE devices` |
| Recovery by an organization (`organizations.rs:3731`) | *mail* → [`INSERT devices`, new refresh tokens, with a new password] → [`DELETE twofactor` → `UPDATE devices`, forgets remembered ones, without the second factor] → `INSERT users` → *log out* → *event* |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Rotation, before the first item | Folders and Sends under the new key, items and account under the old one | Old and new key are both needed | High | DB-05 |
| Rotation, between two items | A vault under two keys | The same | High | DB-05 |
| Rotation, before `INSERT users` | Every personal item under the new key, and the old one behind the password. New refresh tokens, and access tokens that are still accepted | The client that rotated, or a stored copy of the new key, see below | High | DB-05 |
| Rotation, another device adds an item meanwhile | It is under the old key, and the rotation succeeds | The old key is gone | High | DB-05 |
| Rotation, another device edits an item meanwhile | The later write. The edit under the old key, or the rotation's copy without the edit | None | High | DB-05 |
| Rotation, the answer to the last write is lost | The rotation is complete, the client got an error and wasn't told which key is valid | Log in with the new password | Medium | DB-05 |
| Password, address or stamp, before `INSERT users` | The old password, address and stamp, new refresh tokens. Access tokens from before are still accepted | Log in again | Medium | DB-05 |
| Recovery, before `INSERT users` | A mail about it and the old password. If it was asked for, no second factor | Repeat | **High**: the account has lost its second factor | Recovery and takeover follow-up |

#### What a rotation leaves

Lost before `INSERT users`, the last write, these don't fit together. An upgrade is a rotation that takes an account from
version 1 to version 2 of the encryption:

| | Ordinary rotation | Upgrade |
|---|---|---|
| Personal items, folders and Sends that were in the request | New key | The same |
| The account key that the master password unlocks, and the private key of the account | Old. Login still takes the old password, and gives a key that opens none of the items above | The same. The token that leads from the old key to the new one is stored with the account, so it is lost too |
| The account key as wrapped for passkeys, trusted devices and confirmed emergency contacts | **New, stored before the first Send.** Whoever can unwrap one of these can still open the items. For a trusted device the test checks the stored wrap. It doesn't unwrap it, as its ciphertext is synthetic | The same |
| The account key as wrapped for the recovery by an organization (`accounts.rs:1812-1828`) | **New**, as above | **Old: `reset_password_key` is kept.** A `v2_upgrade_token` is stored next to it, which leads from the old key to the new one |
| The signing key | New, for an account that was on version 2 already | New |
| Items of organizations | Not part of a rotation. The password still opens them, by way of the old account key and private key | The same |
| Refresh tokens of every device | Replaced, so none of them works | **Kept** |
| Access tokens from before | **Still accepted**, as the guard compares the stamp of the account (`src/auth.rs:717`), and that wasn't saved. They run out by themselves, by default after two hours | The same |

A rotation that stops earlier leaves the same, up to the write that it reached. The refresh tokens still work until all
items are written.

What a rotation checks, it checks before its first write, with rows that it doesn't lock. The comparison of the key id
(`accounts.rs:1745-1749`) only works for accounts that have one, and not for a second rotation at the same time.

### Organizations and access

| Operation | Sequence |
|---|---|
| Create (`organizations.rs:209`) | `INSERT organizations` → **R**, `INSERT users_organizations` → `INSERT collections` |
| Invite (`organizations.rs:1334`) | [`INSERT invitations`, `INSERT users`] → `{` `INSERT users_organizations`, `INSERT users_collections`, `INSERT groups_users` `}` → **R** → [*mail*, and deletes the membership when that fails] → *event* |
| Accept (`organizations.rs:1564`) | `DELETE invitations` → policy reads → **R**, `INSERT users_organizations` → *mail* |
| Confirm (`organizations.rs:1726`) | policy reads → *event* → [*mail*] → **R**, `INSERT users_organizations` → [`INSERT collections`, `INSERT users_collections`] → *notify*, **also when that failed** |
| Edit (`organizations.rs:1851`) | `{` `DELETE`, `INSERT users_collections` and `groups_users`, `INSERT users_organizations` `}` → **R** → *event* |
| Revoke, restore (`organizations.rs:3031`, `:3154`) | **R**, `INSERT users_organizations` → *event* → [restore: the member's own collection]. **Nobody is notified** |
| Remove (`organizations.rs:2000`) | *event* → *notify* → [`DELETE invitations`] → **R** → `{` `DELETE groups_users`, `DELETE users_organizations`, `DELETE users_collections` `}` → **R** |
| New collection (`organizations.rs:545`) | `INSERT collections` → *event* → per group: `INSERT collections_groups` → per member: **R**, `INSERT users_collections` |
| Access to several collections (`organizations.rs:620`) | per collection: **R**, `INSERT collections` → *event* → per group: `INSERT collections_groups` → per member: **R**, `INSERT users_collections` |
| Update of a collection or a group (`organizations.rs:718`, `:3455`) | `{` `DELETE`, `INSERT` one by one `}` → **R** |
| Delete of a collection or a group (`organizations.rs:820`, `:3537`) | *event* → `DELETE` of each of its relations → `DELETE collections` or `groups` |
| Policy (`organizations.rs:2687`) | [per member who doesn't comply: *mail*, `INSERT users_organizations`, revoked] → `INSERT org_policies` → *event* → [Send policies that follow from it] → [the members' own collections] |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Create, after `INSERT organizations` | An organization that nobody is in | Only the administrator can delete it | Medium | DB-06 |
| Create, before `INSERT collections` | An organization without a collection | Add one by hand | Medium | DB-06 |
| Registration, after `DELETE invitations` (`accounts.rs:648-706`) | No account and no invitation. Where registration is closed and no mail is sent, **it is refused from then on** | Invite again | Medium | DB-06 |
| Accept, after `DELETE invitations` | The member is still invited, and has an account already | Accept again | Low | DB-06 |
| Confirm, before `INSERT users_organizations` | A mail and a notification about a membership that isn't confirmed | Confirm again | Low | DB-06 |
| Confirm, before the member's own collection | A confirmed member without it, where a policy requires one | None on its own: a member is only confirmed once | Medium | DB-06 |
| Revoke, **R** fails | The member is revoked and isn't told. The client keeps showing the vault | The next revision | **High**: access is withdrawn and the client doesn't know | DB-04 |
| Remove, before the transaction | A notification and an event about a removal that didn't happen | Remove again | Low | DB-06 |
| New collection or access to several, between two grants | Some have the access that was chosen, others don't, or still have more | Repeat. A new collection would be there twice | Medium | DB-06 |
| Delete of a collection, after its relations | A collection that nobody has access to | Delete again | Medium | DB-06 |
| Policy, before `INSERT org_policies` | Revoked members, and no policy | Repeat, or restore them one by one | Medium | DB-06 |

### Sends

| Operation | Sequence |
|---|---|
| Create, edit (`sends.rs:235`, `:533`) | `SELECT org_policies` → **R** → `INSERT sends` → **R** → *notify* → *event* |
| Reserve a file (`sends.rs:265`) | `SELECT org_policies` → [size of the other files] → **R** → `INSERT sends` → *event* |
| Upload (`sends.rs:337`) | `SELECT sends` → `SELECT org_policies` → *is there a file already* → *store file* → **R** → *notify* |
| Upload of another size than reserved (`sends.rs:388-401`) | as above, and instead of storing it: **the Send is deleted**, in the sequence of a delete → *event* → an error |
| One-time code (`auth/send.rs:118-171`) | `INSERT sends_otp` → *mail*. On use: `DELETE sends_otp`, and only the one that deletes it gets a token |
| Access to a text (`sends.rs:419`) | `SELECT sends` → **R** → `UPDATE sends`, counts if the limit allows → *event* → **R** → *notify* → *text* |
| Access to a file (`sends.rs:450`) | `SELECT sends` → **R** → `UPDATE sends` → **R** → *notify* → *sign URL* → *event* |
| Delete (`send.rs:293`) | **R** → *delete files*, errors ignored → `DELETE sends_otp` → `DELETE sends` → **R** → *notify* |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Reserve, never uploaded | A Send without a file, which its owner sees | Delete it. It expires | Low | FIL-03 |
| Upload, after the file | The file is there and other devices weren't told | The next revision | Low | DB-04 |
| Upload of another size, before `DELETE sends` | A Send that is listed and has no file, with an error about the database instead of the size | Upload again with the right size, or delete it | Low | FIL-03 |
| Access, after `UPDATE sends` | The access is counted and nobody got the content. For a limit of one, nobody will | The owner raises the limit | Low, and the side to fail on | Keep |
| Access to a file, signing fails | The same | The same | Low | FIL-03 |
| Delete, before `DELETE sends` | A Send that is listed, and accepts accesses, without its file | Delete again | Medium | FIL-03 |
| Delete, the files can't be deleted | The row is gone, the files stay and nothing refers to them | None | Medium | FIL-03, FIL-04 |

Counting is one conditional `UPDATE`, so two accesses at once don't both get the last one. Moving it into a transaction
must keep that condition.

### Files and rows

Four paths, and no two are alike. FIL-03 has to look at each:

| | Order | Stopped in between |
|---|---|---|
| Upload to a Send | row at the reservation, file, **R** | A row without a file |
| Upload to a Send, wrong size | files, `DELETE sends_otp`, `DELETE sends` | A row without a file. It is meant to end with neither |
| Delete a Send | files, `DELETE sends_otp`, `DELETE sends` | A row without a file. An error while deleting the files is ignored, and leaves files without a row |
| Delete an attachment | `DELETE attachments`, file, **R** | A file without a row. An error while deleting the file is the answer |

### Attachments

| Operation | Sequence |
|---|---|
| Reserve (`ciphers.rs:1837`) | access reads → [size of the others, with a limit] → `INSERT attachments` → **R** → *notify*, **before there is a file** → reads for the answer |
| Upload (`ciphers.rs:1903`) | reads → [`INSERT attachments`, corrected size, or `DELETE attachments` when it differs too much] → *store file* |
| Upload of older clients (`ciphers.rs:2084`) | reads → `INSERT attachments` → *store file* → **R** → *notify* |
| Delete (`ciphers.rs:2742`) | reads → `DELETE attachments` → *delete file* → **R** → *notify* → *event* |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Reserve, never uploaded, or while storing | A row without a file, or with a part of one on a local disk. Nothing tells it from a complete one | Delete it and upload again | Medium | FIL-03 |
| Upload, after the corrected size | The right size and no file | The same | Low | FIL-03 |
| Delete, before the file | A file that nothing refers to | None | Medium | FIL-03, FIL-04 |
| Delete, the file can't be deleted | The row is gone, the answer is an error and the revision is old | Other devices still list it | Medium | FIL-03, DB-04 |

### Emergency access

| Operation | Sequence |
|---|---|
| Invite (`emergency_access.rs:210`) | [`INSERT invitations`, `INSERT users`] → **R**, `INSERT emergency_access` → *mail* |
| Accept (`emergency_access.rs:341`) | `DELETE invitations` → `SELECT emergency_access` → **R**, `INSERT emergency_access` → *mail* |
| Confirm, initiate, approve, reject (`:402`, `:455`, `:506`, `:547`) | **R**, `INSERT emergency_access` → *mail*. When the mail fails, the answer is an error and the change stays |
| Take over (`emergency_access.rs:706`) | `INSERT devices`, new refresh tokens → `INSERT users`, the new password → `DELETE twofactor` → per organization: as the removal of a member. **Nobody is logged out by a notification** |

| Stops | Left behind | Recovery | Severity | Target |
|---|---|---|---|---|
| Accept, after `DELETE invitations` | The contact is still invited, and has an account already | Accept again | Low | DB-06 |
| Approve, the mail fails | The access is granted, the owner got an error | It shows after a reload | Medium | DB-06 |
| Take over, before `INSERT users` | The old password, sessions ended | Repeat | Medium | Recovery and takeover follow-up |
| Take over, before `DELETE twofactor` | The new password, with the second factor of the owner | Repeat while the access is granted | Medium | Recovery and takeover follow-up |
| Take over, between two organizations | A member of some of them still, under another person's password | Repeat | **High** | Recovery and takeover follow-up |

## Errors that are read as an answer

Every place in `src/db/models` was checked where the error of a statement is dropped: `.ok()`, `unwrap_or*`, `is_ok()`,
and `if let Ok`. What parses JSON, or takes a connection for a job, is left out. A missing connection and a missing row
look the same to the caller. The lines are those of the call that drops the error.

**A whole answer is silently incomplete.** Status 200, and the client takes it for the truth.

| Lines | What is missing |
|---|---|
| `organization.rs:1257`, `:1272`, `:1283` `Membership::find_*_by_user` | All organizations of a sync and a profile. Deleting an account also skips its check for the last owner (`user.rs:510`) |
| `folder.rs:226` `FolderCipher::find_by_user` | The folder of every item in a sync. The folders themselves are another query, which panics (`folder.rs:131`) |
| `favorite.rs:98`, `archive.rs:114` | Every favorite, every archived state in a sync |
| `cipher.rs:1495`, `:1511` `get_collections_with_cipher_by_*` | The collections of every item in a sync or an organization's export |
| `cipher.rs:1288`, `:1317`, `:1391`, `:1426` `get_collections`, `get_admin_collections` | The collections of one item. An update compares with them, so it then adds and **never removes** (`ciphers.rs:1309-1333`) |
| `cipher.rs:1020` `get_folder_uuid`, `folder.rs:202` | The folder of one item. A move then skips the `DELETE` and **adds a second folder** |
| `favorite.rs:28`, `archive.rs:30` | One item's favorite and archived state. An edit decides by it whether to write |
| `organization.rs:1307` `find_any_state_by_user` | The organizations that taking over an account has to leave: the account **stays a member** |
| `organization.rs:1376`, `:1444`, `collection.rs:912`, `group.rs:275` | Members and upgrades of a list, and what a member may manage |
| `cipher.rs:1200`, `device.rs:331` | Numbers and dates on the admin page |

**A rule isn't applied.** The check finds nothing to enforce.

| Lines | Consequence |
|---|---|
| `org_policy.rs:267` `find_by_org_and_type` | An enabled policy counts as absent: two-factor login and single organization when a member accepts, is confirmed or restored, personal ownership, account recovery and the rules for its enrollment. **Tested**: a member without a second factor is refused with 400, and restored with 200 when the lookup fails (`org_policy.rs:328-343`) |
| `two_factor.rs:146` | One method counts as not set up. The list that a login asks for is loaded elsewhere and does fail |
| `two_factor_incomplete.rs:82` | Not a check of the second factor: it keeps track of logins that wait for one, to mail about those that never finish. It is only used with mail. Where the login is known already, it is added again, which fails on its key, and so does this step of the login |
| `organization.rs:1328`, `:1347` `count_accepted_*` | The single organization policy finds no other membership, and lets the member in (`org_policy.rs:352-368`) |
| `organization.rs:1562` `find_by_user_and_policy` | A member who removes their second factor isn't revoked where the policy requires one |
| `organization.rs:1502` `count_confirmed_by_org_and_type` | None. It counts no owner, which refuses to remove one |
| `event.rs:268`, `:276`, `:284` | A user's event isn't logged for their organizations |
| `device.rs:355` | No push is sent |

**Something exists and is reported as missing, or as not allowed.** A 4xx instead of a 5xx, which a client doesn't
retry.

| Lines | Consequence |
|---|---|
| `device.rs:273`, `user.rs:621` | In the guard, 401. **The client may log out** |
| `device.rs:310` | In a refresh, `invalid_grant`. **The client may log out** |
| `user.rs:617` | "Username or password is incorrect" at login, and an account that seems free at registration |
| `device.rs:273`, `:296`, `:320` | At login, an unknown device: it is stored again and a mail may be sent. The other two: no push token to clear, and no last activity |
| `organization.rs:792`, `:810`, `:1235`, `:1246`, `:1513`, `:1529`, `:1651`, `:1663`, `:1695` | No such organization or member, or no access. In `OrgHeaders` 401 |
| `cipher.rs:1026`, `:1039`, `collection.rs:285`, `:404`, `:419`, `:656`, `:683`, `:1068`, `folder.rs:126`, `group.rs:216`, `:231`, `attachment.rs:157`, `send.rs:322`, `:327` | "Doesn't exist". An attachment that isn't found is skipped during an edit or a rotation, and **keeps its old key** (`ciphers.rs:711-717`) |
| `collection.rs:742`, `:772`, `:850`, `group.rs:547`, `:566` | No write access |
| `emergency_access.rs:285`, `:311`, `:326`, `:341`, `:362` | No such contact. `:285` lets a second invitation through, `:362` refuses a registration |
| `auth_request.rs:128`, `:137`, `:164`, `send.rs:501`, `sso_auth.rs:117`, `:129`, `two_factor_duo_context.rs:23`, `webauthn_credential.rs:166`, `user.rs:632`, `:786`, `:800`, `:819` | The login, code or key is invalid |
| `user.rs:708`, `:714` | No invitation: registration is refused. It can also be a failed `DELETE` |
| `user_signature_key_pair.rs:116` | A v2 account without its signing key |
| `cipher.rs:1188`, `:1217`, `collection.rs:392`, `group.rs:205`, `event.rs:324`, `organization.rs:1387`, `attachment.rs:196`, `:254` | Counts of 0 on the admin page |

**A failed read causes writes.**

| Lines | Consequence |
|---|---|
| `emergency_access.rs:89-103` | `user.rs:617` finds no account for an invited contact, so the list of contacts deletes all pending invitations of that address, and moves the revision of everyone who sent one |
| `device.rs:273` at a login | A new row replaces the device, and a mail may be sent |

**A write fails and nobody learns of it.**

| Lines | Consequence |
|---|---|
| `user.rs:542-579` | The revision. See findings 7 and 8 |
| `group.rs:292` `Group::update_revision` | The revision of a group. Nothing calls it today |
| `send.rs:298` | Files of a deleted Send stay |
| `cipher.rs:676`, `auth_request.rs:221`, `two_factor_duo_context.rs:73`, `emergency_access.rs:98` | Cleanup, which is tried again |
| `accounts.rs:693`, `:710` | At registration: no two-factor login by mail where it is required, and an emergency contact that stays invited |
| `accounts.rs:2167` | The address is reported as verified and isn't |
| `identity.rs:601` | Another verification mail isn't counted, so the limit doesn't hold |
| `two_factor/mod.rs:121` | A recovery code is made and not stored |
| `ciphers.rs:1964` | An attachment of the wrong size stays listed |
| `events.rs:337`, `:399`, `:434` | The event |
| `auth/send.rs:143` | A code that couldn't be mailed stays valid until it expires |
| `identity.rs:725` | The push registration of the device. The next login tries again |

The other loads, 68 of them, use `.expect("Error loading ...")`. They panic, which answers 500 and rolls back an open
transaction. That is the better of the two, and IAM-04 can build on it: the status is right, and only the log is noisy.

## Round trips

### Method

[`pg-proxy.mjs`](../../tools/standalone-baseline/pg-proxy.mjs) stands between the real server and PostgreSQL and reads
the messages of the client. libpq waits for an answer to everything that it sends.

**What counts as one:** each simple `Query` message, and each extended exchange up to its `Sync`. So `BEGIN` and
`COMMIT` count, and so do a statement that is prepared separately and the check of a connection from the pool.
Connecting and logging in to PostgreSQL don't.

The numbers are exact, not sampled, and [`round-trips.test.mjs`](../../tools/standalone-baseline/round-trips.test.mjs)
fails when one changes. That is intended: a package that changes the queries records the new number with
`--test-update-snapshots`, and the review shows it. They hold for the paths and the data that were measured.

The server has a pool of one connection, which has run the same request before. Mail, push and events are off.

**On a new connection** each distinct statement takes one more round trip to prepare it. Diesel prepares per connection,
so this comes back after `DATABASE_IDLE_TIMEOUT` and a restart. For the sync of an empty personal vault:

| When the sync runs | Round trips | |
|---|---|---|
| On a connection that has run it before | 23 | 21 statements, 2 checks |
| First after the server restarted, with an access token from before | **43** | and 20 to prepare |
| After the server restarted, and then a login | **40** | and 17 to prepare, as the login prepared three |

### Results

"Commits" are the statements that can have to wait for a synchronous standby: one per transaction, and one per write
outside of one. "Waits" estimates how many of them do wait: those that changed a row, going by the completion tags of
PostgreSQL, such as `UPDATE 1`. No standby took part. The two differ by the `DELETE archives` of an item that isn't
archived.

| Class | FND-02 assumes | Measured | Commits | Waits | |
|---|---|---|---|---|---|
| Sync, S-personal: 300 items | 21 | **23** | 0 | 0 | Over. 21 statements and 2 checks of a connection |
| Sync, one organization | 23 | **25** | 0 | 0 | Over by the same 2 |
| Sync, S-org: 2 organizations, 300 items | 25 | **27** | 0 | 0 | Over by the same 2 |
| Sync, S-large: 500 members, 2 000 items | 23 | **25** | 0 | 0 | Over by the same 2, for a member. An owner has **26** |
| Sync, S-org without groups | | 25 | 0 | 0 | |
| Light read: revision date | 3 | 3 | 0 | 0 | As assumed, and nothing to spare |
| Edit, own item | 10 | **20** | 6 | 5 | Over |
| Edit, and another folder and favorite | 10 | **26** | 10 | 9 | Over |
| Create, own item | 10 | **18** | 6 | 5 | Over |
| Edit, shared, by an owner, E recipients | 10 | **28 + 2 × E** | 4 + 2 × E | 3 + 2 × E | Over. 32 for 2 members, 34 when one of them also has access through a group, 50 for 11 members |
| Password login, known or new device | 15 | 8, 9 | 1, 2 | 1, 2 | Within |
| Refresh | 10 | 5 | 2 | 2 | Within |
| Reserve an attachment | 10 | **13** | 2 | 2 | Over |
| Reserve a file Send | 10 | 7 | 2 | 2 | Within |
| Upload, attachment or file Send | 10 | 8, 7 | 0, 1 | 0, 1 | Within |
| Grant of an attachment | 10 | 6 | 0 | 0 | Within |
| Grant of a file Send | 10 | 2 for the token, 5 | 0, 3 | 0, 3 | Within, but see 3 below for its waits |
| Download, served by the application | 2 | 0 | 0 | 0 | Within. The token is enough |
| Import of N items | 1 per item | **9 + 5 × N** | 2 | 2 | Over. 14 for 1, 59 for 10, 509 for 100, 5 009 for 1 000 |

A sync makes as many round trips for an empty vault as for 300 items. It depends on the number of organizations, on
whether groups are enabled, and on what the account may see in them. An account on version 2 of the encryption wasn't
measured: it can read its signing key too (`user.rs:348`).

E is the length of the list of members with access of their own plus that of members with access through a group
(`cipher.rs:561-573`). Nothing removes those that are in both. So 1 028 round trips for 500 recipients is for data like
that of the test, where each member is in one list, once. The
test fills a tenth of S-large to stay quick. The whole cohort, with 2 000 items and 498 invited members, was measured by
hand with the same 25 and 26, and so was the import of 1 000. The edit was measured with 2 and 11 confirmed members, and
the number for 500 is calculated from the two.

### For the owner of FND-02

These are calculations: round trips or estimated waits times 40 ms, against what the budgets of FND-02 leave for them. **No
latency at ingress was measured.** What a budget leaves is the same for p95 and p99, except where the table says
otherwise.

| Column of FND-02 | Class | Takes | Leaves | |
|---|---|---|---|---|
| P3, remote site | Sync, S-personal | 23 × 40 = 920 ms | 850 ms | **70 over** |
| | Sync, S-org | 27 × 40 = 1 080 ms | 1 000 ms | **80 over** |
| | Sync, S-large, a member | 25 × 40 = 1 000 ms | 1 000 ms | Fits exactly |
| | Sync, S-large, an owner | 26 × 40 = 1 040 ms | 1 000 ms | **40 over** |
| | Edit, own item | 20 × 40 = 800 ms | 400 ms | **400 over** |
| | Create, own item | 18 × 40 = 720 ms | 400 ms | **320 over** |
| | Reserve an attachment | 13 × 40 = 520 ms | 400 ms | **120 over** |
| P2, and writer site of P3 | Edit or create, own item | 5 × 40 = 200 ms | 100 ms at p95, 200 ms at p99 | **100 over** at p95, fits exactly at p99 |
| | Grant of a file Send | 3 × 40 = 120 ms | 100 ms at p95, 200 ms at p99 | **20 over** at p95 |
| | Refresh, reserve, import | 2 × 40 = 80 ms | 100 ms | Fits |

1. **Sync** is over in S-personal and S-org by the two checks of a connection that FND-02 doesn't count, and in S-large
   for an owner. A member of S-large fits with nothing to spare.
2. **Edits** are over by the most, and "Single cipher edit" is the class for which both columns have to change.
3. **The strict rule** is one round trip per commit, and the budgets have room for two. DB-06 solves it for edits: in
   one transaction they wait once.
4. **Edit of an item that 500 members share,** each in one list. 1 003 waits are 40 s with a synchronous standby, and
   1 028 round trips are 41 s from the remote site. Within a site, at 1 ms, the edit still takes a second. FND-02 has
   no class for it. One `UPDATE` for all affected users, as `try_update_uuid_revisions` has already, solves it: DB-04.
5. **Import of 1 000 items.** 5 009 round trips are 200 s from the remote site, not 40. Batching the `INSERT` alone
   isn't enough, as four of the five are reads and a `DELETE` for rows that can't exist yet. Within a site, at 1 ms,
   they are the whole budget of 5 s.
6. **After a restart of the server,** the sync of an empty personal vault with an existing access token, on a fresh
   connection, takes 43 round trips instead of 23. That is 1 720 ms from the remote site. After a login it takes 40.
   Other requests and vaults differ. Which connections there are after a failover, where FND-01 has stale pools retired,
   and which requests come first, is for DB-07.

The guard and the handler could share one connection, which saves one check per request, and the pool could check only
connections that were idle. Both are for the owner to choose, and neither is done here.

## Interruption tests

[`consistency.test.mjs`](../../tools/standalone-baseline/consistency.test.mjs) runs the real server behind the same
proxy. At a chosen statement the proxy does one of four things:

| Mode | What happens | Stands for |
|---|---|---|
| `cut` | The connection is lost before the statement arrives | A lost connection, or a process that dies there. The request never gets another connection, so the rows are the same. The process does go on, which shows what it still sends afterwards |
| `cut-after` | The statement runs, PostgreSQL reports that it is done, and that report is lost | The commit that the server doesn't learn of |
| `fail` | PostgreSQL raises an error instead | A failed statement, such as a lock that isn't granted |
| `hold` | The statement waits until the test goes on | Two requests at once, without guessing at times |

**Why a proxy.** The server needs no seam, and nothing of it is in production. It can interrupt a read and a `COMMIT`,
which a trigger can't, and needs no rights in the database, which ending a session from outside does. It also counts.
It acts on the statement itself, so nothing depends on timing.

### What they show

| Test | DB-01 observation | Target | Package |
|---|---|---|---|
| Rotation, lost before each kind of write | The vault is under two keys, and finally all under one that the password doesn't give. The wrap that is stored for a trusted device is of the new key. Access tokens are still accepted | DB-05 · Target verified: all old, and refresh tokens still work |
| Rotation, another device adds an item | Both succeed, and the item is under the old key | DB-05 · Target verified: one of them is refused |
| Password change, lost before the account | Old password, other device logged out and its refresh token refused. Its access token is still accepted | DB-05 · Target verified: nothing changed |
| Edit with folder, favorite and attachment, lost at three points | Each time a part, and a newer revision. First the name and the key of the attachment | DB-06 · SQL target verified by DB-04 |
| Delete of an item, lost before its own row | An item without folder, favorite, attachment and file | DB-04 · Target verified for standalone hard delete |
| New organization, lost before its collection | The rows of the organization and the membership, and no collection | No rows | DB-06 |
| New collection for two members, lost between them | The rows of the collection and of one grant | No rows | DB-06 |
| Removal of a member that fails | It is announced | It isn't | DB-06 |
| Revocation whose revision fails | Revoked, old revision | DB-04 · Target verified |
| Import, lost halfway | **Nothing is stored** | The same: it is at its target | |
| Import whose revision fails | Stored, old revision, 200 | DB-04 · Target verified |
| Import, answer to the commit lost | Stored, old revision, an error | DB-04 · Target verified |
| Sync between a revision and its data | The device misses the folder | DB-04 · Target verified |
| Delete of a file Send, lost before its row | It is listed without its file | Both are there | FIL-03 |
| The only access to a Send, answer lost | It is used up | The same: it is the side to fail on | |
| Failed reads in a sync | 200, and the item is in no folder, or there are no organizations | A 5xx | IAM-04, owner to confirm |
| Failed reads in a guard, a login and a refresh | 401, 400, `invalid_grant` | A 5xx | IAM-04 |
| Refresh whose first or second write fails | 400, with and without `invalid_grant` | A 5xx | IAM-04 |
| Policy that can't be read, for a member that it refuses | 200, and the member is restored | A 5xx, and the member stays revoked | IAM-04, owner to confirm |
| Emergency contact that can't be read, invited by two accounts | 200 and no contacts. Both invitations are deleted, and the other account has a newer revision | A 5xx, and both invitations are there | IAM-04, owner to confirm |

**DB-04 verification.** The four DB-04 fixtures in this table now assert their target. The compound edit fixture also
asserts its target for SQL rows. The interrupted standalone hard delete fixture asserts that both SQL rows and
attachment bytes survive a cut before the cipher delete commits. See [DB-04](DB-04-revisions-with-data.md) for the new boundaries and
measurements.

**DB-05 verification.** The two rotation fixtures and the password change assert their target. Hazards 1 and 2 are closed, and
hazard 9 for the password, the address and the security stamp. Recovery by an organization and taking over an account are
as they were, and belong to a follow-up package. See [DB-05](DB-05-atomic-key-rotation.md#for-other-packages).

**To flip one**, change its line in `NOW` at the top of the file from `CURRENT` to `TARGET`. Both states are written in
the test, and a test fails when the server is at the other, or at neither. Statuses are compared exactly. Where a
package chooses another way to be consistent, such as deleting the row of a Send before its file, it changes the target
with it.

### Running them

```bash
tools/standalone-baseline/run.sh postgresql --test-name-pattern="interrupted between writes"
tools/standalone-baseline/run.sh postgresql --test-name-pattern="round trips"
```

They are part of the baseline, and CI runs them with it. Each part starts a server of its own, and they run at the same
time: about 20 and 10 seconds. Most of the first is the server, which tries to write a revision, a device or an account
ten times in five seconds. Everything else proceeds as soon as it can. Nothing waits without an end: a request that
isn't answered fails after 15 seconds, and a statement is only held for as long as the test needs.

**A report can hang the run.** `--test-force-exit`, which `run.sh` uses, can end a test file in the middle of its
report. The runner of Node.js 24.15 then waits for the rest in an endless loop. It happened when servers failed to start
and the errors held their whole logs, so these tests shorten that error. Other files of the harness can still run into
it.

### Other databases

They are skipped on SQLite, MySQL and MariaDB. The proxy speaks the protocol of PostgreSQL, and SQLite has no connection
to cut. The sequences are those of the same code, so the gaps between the writes are the same. What differs:

- **SQLite** has one writer. `BEGIN IMMEDIATE` makes a second one wait or fail at the start of a transaction, and
  outside of transactions other requests still come in between. There is no lost connection, only a process that dies.
  Of imports, unit tests already show with a trigger that they store all or nothing
  (`personal_import_is_all_or_nothing`).
- **MySQL and MariaDB** roll the whole transaction back at a deadlock, which is why nothing is tried again inside one
  (`db/mod.rs:413-422`). Their upserts are other statements, and they prepare others, so the round trips may differ.
  They weren't measured.

## For other packages

- **DB-02** Nothing here runs before the pool exists. A connection costs a check at each use and its prepared
  statements when it is new. A separate one for the bootstrap must not come out of the pool of the requests, most of
  which take one more than once.
- **DB-03** Servers that started together on an empty database ran the same migrations, and some of them failed.
  See [below](#servers-that-start-together). [DB-03](DB-03-serialized-migrations.md) lets them take turns. These tests
  still start one server by itself first, so that they don't see its migrations.
- **DB-04** Write the revision in the same transaction as the data, in one statement for all users in a stable order,
  and return its error. Take its time **as late as possible**: clients compare it with their own clock at the start of
  their last sync, so a revision that was taken before another device synced, and committed after, is still missed. The
  test for the sync in between checks that. Keep the revision of a user from going back when the clocks of two replicas
  differ. The operations without a transaction need one first, or the revision has nothing to join. Flip four lines.
- **DB-05** Put everything from `accounts.rs:1799` on in one transaction, with the checks inside and the account row
  locked. An item that another device adds doesn't touch that row with a condition, so every write of a personal item
  has to lock or compare it too. Notify only after the commit. An attachment that can't be read must fail the rotation
  and not be skipped. Flip two lines, and a third if it takes on the password. With that come the address and the stamp.
- **Recovery and takeover follow-up** Recovery by an organization and taking over an account, each atomic with ending the
  sessions.
- **DB-06** Edits, deletes, new organizations, collection access, and everything that deletes in a loop. Decide for
  actions on several items whether they are all or nothing. Move events, mails and notifications behind the commit.
  Keep the conditions of `register_access` and of the one-time code. Delete files after the commit, never inside.
  Flip five lines.
- **IAM-04** The guards, login and refresh, from the [list](#errors-that-are-read-as-an-answer). A lookup has to tell an
  error from a missing row, as `.optional()` does. A refresh also has two writes, whose errors have different answers.
  Flip two lines. Three more if it takes on the rest: a sync without folders or organizations, **a policy that isn't
  enforced**, which was reproduced with a member who is restored without the second factor that the policy asks for, and
  the emergency contacts that delete invitations.
- **FIL-03** [Four paths](#files-and-rows), each with its own order: the upload to a Send, the same with another size,
  deleting a Send and deleting an attachment. Neither order is right by itself. A reserved attachment and a complete one
  have the same row. Flip one line.
- **BUS-04** What is sent before its write, or although it failed: removing and confirming a member, a password change,
  a recovery by an organization, a reserved attachment. [Done](BUS-04-forward-committed-events.md#producers) for the
  notifications. The events and mails of these operations are DB-06's.
- **AVL-01** Writes by operation are in the tables above, and the `GET` routes that write [with the
  logins](#login-refresh-and-sync). Most reads need no write, but the list of emergency contacts can make some, a
  refresh needs two, and a new session one or two. Access to a Send is a write. A server that can only read can answer a
  sync, and can't keep a session alive.

#### Servers that start together

This is how it was before [DB-03](DB-03-serialized-migrations.md). Now one migrates while the others wait.

Five servers that start at the same time on an empty PostgreSQL database, in 13 tries: between one and all five became
ready. The others panic in `db/mod.rs:630`, and the process ends. How it fails depends on how far the others are:

```
Error running migrations: DatabaseError(UniqueViolation, "duplicate key value violates unique constraint \"__diesel_schema_migrations_pkey\"")
Error running migrations: DatabaseError(UniqueViolation, "duplicate key value violates unique constraint \"pg_type_typname_nsp_index\"")
Error running migrations: QueryError(DieselMigrationName { name: "2021-04-30-233251_add_reprompt", version: MigrationVersion("20210430233251") }, DatabaseError(Unknown, "column \"reprompt\" of relation \"ciphers\" already exists"))
```

The first is the most frequent. To see it, with an empty database in `VW_BASELINE_DATABASE_URL` and the server in
`VW_BASELINE_BIN`:

```bash
node --input-type=module -e '
const { Server } = await import(`${process.cwd()}/tools/standalone-baseline/lib.mjs`);
const starts = Array.from({ length: 5 }, () => Server.start({ DATABASE_URL: process.env.VW_BASELINE_DATABASE_URL }));
for (const { status, reason } of await Promise.allSettled(starts))
    console.log(status, reason?.message.match(/Error running migrations.*/)?.[0] ?? "");
process.exit();'
```

### Gaps in the plan

These hazards have no package that names them in its acceptance criteria. Each has one proposed owner, **owner to
confirm**:

| Hazard | Proposed | Why |
|---|---|---|
| Failed reads that make a sync incomplete (3) | IAM-04 | FND-01 requires the whole answer to fail. IAM-04 changes the same lookups for guards, login and refresh |
| Policies that aren't enforced when their lookup fails (3) | IAM-04 | The same change |
| Listing the emergency contacts deletes invitations when a lookup fails (11) | IAM-04 | The same lookup as at login |
| Interrupted change of the password, the address or the security stamp (9) | DB-05 | They share `set_password` and the order of the writes with a rotation |
| Interrupted recovery by an organization (9) | Recovery and takeover follow-up | The same, and it removes the second factor before it saves |
| Interrupted takeover by an emergency contact (9) | Recovery and takeover follow-up | The same, and it leaves the organizations one by one |

### Not covered

- Login with SSO, devices or passkeys, two-factor login, push, mail and the admin page were read and not run with
  interruptions. Neither were the steps of emergency access, recovery by an organization, sharing, moves and groups:
  what is said about them comes from the code. The same goes for an edit during a rotation, and for the upgrade of an
  account.
- Statements with events, push or mail on weren't counted.
- Latency wasn't measured. The times above are round trips times 40 ms.
- Files were only on a local disk. What an interrupted write leaves in object storage is for FIL-01 and FIL-03.
