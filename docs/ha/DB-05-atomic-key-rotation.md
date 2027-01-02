# DB-05 Make account key rotation atomic

Work package [DB-05](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence). It closes hazards 1 and 2 of
[DB-01](DB-01-consistency-boundaries.md#findings), and the part of hazard 9 that changes the password, the address or the
security stamp.

A rotation replaces the key of an account, the *user key*. Everything personal is under that key, so the client sends all
of it again, encrypted with the new one. Until now each row was a write of its own. A rotation that stopped halfway left a
vault under two keys, and another device could add an item under the old key while the rotation was under way.

Now a rotation is one transaction on SQLite, PostgreSQL, MySQL and MariaDB. Either every row is under the new key and the
account has it, or nothing has changed.

## What a rotation does

`rotate_account` in `src/api/core/accounts.rs` serves both endpoints, `rotate-user-account-keys` with a new password and
`rotate-user-keys` without.

1. Check the request by itself, and hash the new password. That is slow, so nothing is locked yet.
2. Begin a transaction (`DbConn::transaction_with_revision` of DB-04) and lock the account. On PostgreSQL the rows that it
   is going to write are locked before, see the [order of the locks](#order-of-the-locks).
3. Stop here with success if this exact rotation is stored already, see [a lost answer](#a-lost-answer).
4. Refuse if the account was revised since the request authenticated. Each write of a personal item revises it, so that
   covers the security stamp, the keys and the set of items.
5. Read everything that is under the user key, and check the request against that.
6. Update the folders, emergency contacts, recovery keys, passkeys, Sends, items with their attachments, trusted devices,
   refresh tokens, the signature key pair, and the account with its new key and security stamp.
7. Commit, with one revision date.
8. Tell the other sessions, over their sockets and by push.

An error at any step before the commit rolls everything back, and then nobody is told anything.

### What is checked inside the transaction

| | Refused with |
|---|---|
| The account was revised since this request authenticated | 409 |
| An item was saved since the client read it, by its `lastKnownRevisionDate` | 409 |
| The client rotates a key that isn't the current one, for accounts with a key id | 409 |
| An item, folder, Send, emergency contact, recovery key, passkey or trusted device is missing from the request | 400 |
| An attachment is missing whose key is under the user key, or under an item key that the rotation adds or removes | 400 |
| The private key of the account is the stored one, so it can't be under the new user key | 400 |
| The public key or the verifying key is another one, or the account would go back to version 1 | 400 |

409 means that the client has to sync first. Nothing is written in any of these cases.

### Who else writes

A lock is not enough. A request that authenticated before a rotation can wait for it, and then store something that is
encrypted with a key that is gone. So each request remembers the private key that its account had when it authenticated
(`DbConn::authenticated`). The user key wraps the private key, and only a rotation replaces it. Three places compare it,
under the lock of the account:

- **Every transaction that revises the account.** Since DB-04 those are all writes of personal items, folders, Sends and
  attachments. On PostgreSQL the `UPDATE` of the revision returns the comparison, so it costs no round trip.
- **`User::save`**, which writes the whole row, keys included. It only updates a row that still has the same private key,
  and a rotation states which one it replaces. Without this, a change of the name that was read before the rotation and
  saved after would bring the old keys back.
- **`User::with_current_key`**, for what stores the user key without being a part of the vault. That is the approval of a
  login request by itself, and the copies below with `User::replace_key_copy`.

All three answer 409, and their transaction is rolled back.

The comparison covers a write that comes after the rotation. A write that comes before has to be noticed by the rotation,
and for that it has to revise the account. Otherwise the rotation would store a copy of the key for a public key that it
was told about earlier, next to a private key that is new. `User::replace_key_copy` does both.

The copies of the user key that are in the rows of emergency contacts, memberships and devices are no longer part of
saving such a row. A change of the membership by an administrator that was read before the rotation would otherwise write
the old ones back. They have methods of their own: `save_with_key`, `save_with_recovery_key`, `save_trust`.

These are all places that store the user key, or something that is encrypted with it:

| Stored | Written by | Revises the account |
|---|---|---|
| `users.akey`, `private_key`, `security_state`, `v2_upgrade_token` | Registration, first password, first keys, change of the password, address or KDF, recovery, takeover | Yes, `User::save` |
| `user_signature_key_pairs` | Registration, first password and first keys, before the account has a private key | With the save of the account that follows |
| `ciphers`, `attachments`, `folders`, `sends` | Their own routes | Yes, since DB-04 |
| `emergency_access.key_encrypted` | Confirming a contact, editing it | Yes, that of the grantor |
| `users_organizations.reset_password_key`, `v2_upgrade_token` | Enrolling, accepting an invitation, withdrawing | Yes |
| `devices.encrypted_user_key` and its key pair | Trusting a device, `untrust` and `lost-trust` | **New**, `User::replace_key_copy` |
| `webauthn_credentials.encrypted_user_key` and its key pair | Adding a passkey, replacing its keys | **New**, `User::replace_key_copy` |
| `auth_requests.enc_key` | Approving a login request | No. A rotation doesn't encrypt it again, so it has nothing to notice. The comparison of the key applies |

Deleting a passkey doesn't revise the account. A rotation at the same time then updates no row. `organizations.private_key`
and `users_organizations.akey` are under other keys.

### Order of the locks

On PostgreSQL a transaction takes its row locks in the order of
[DB-06](DB-06-compound-mutations.md#conflict-and-authorization-contract), and within a table by id. A rotation takes them
with one statement per table, all before its first write.

| | Rows | By a rotation |
|---:|---|---|
| 1 | The organization, for administrative changes | - |
| 2 | Memberships | Those of the user, which can have a recovery key |
| 3 | Items, and under them their attachments, folder links, favorites and archive dates | The personal items, and then their attachments |
| 4 | Folders | All of the user |
| 5 | Sends | All of the user |
| 6 | Emergency access | What the user has granted |
| 7 | The account, or several accounts | The own account, `FOR NO KEY UPDATE` |
| 8 | What belongs to one account alone: devices, passkeys, signature keys, second factors | Written after the account is locked |

The order is that of the other writers, which change a row and revise the account last, when they commit. Since DB-06 they
lock an item before they touch its attachments, so the lock of the item keeps them away from both. The rotation locks the
attachments as well, by id after all items, and so doesn't depend on every writer doing that.

The strength of the lock of the account matters as much as its place. Whoever adds a row that refers to the account, such as
an item or an access right to a collection, has a share lock on the account from the foreign key. It goes on to lock other
rows, or to revise the account. `FOR UPDATE` waits for that share lock while it holds everything that the other one needs,
and PostgreSQL ends one of the two. `FOR NO KEY UPDATE` doesn't wait. For the same reason the rotation saves the account with
an `UPDATE`. The upsert of `User::save` names the email among the columns that it sets, which is a unique column, so it
takes the stronger lock even if the email stays as it is.

`User::lock` still takes `FOR UPDATE`. It is for transactions that lock the account first and then only write that account
and rows of the last kind: a change of the password, the address or the stamp, `replace_key_copy` and the approval of a
login. They hold nothing that somebody else could wait for, and save the account with the upsert.

Enrolling in account recovery and accepting an invitation store a recovery key as well. They take the locks of any other
change of a membership: the organization, and then its memberships.

On MySQL and MariaDB every transaction locks the accounts first, as in DB-04. SQLite has one writer. Nothing changes there.

### Waiting for too long

A rotation that doesn't get a lock gives up. Everything is rolled back, nobody is told anything, and the answer is the 503
of [IAM-04](IAM-04-outages-and-rejection.md) with `Retry-After: 5`. The same request can be sent again. How long it waits is
up to the database, and it counts for each lock and not for the request: 5 seconds on PostgreSQL, which `DbConn::transaction`
sets since DB-06, 5 seconds on SQLite, and `innodb_lock_wait_timeout` on MySQL and MariaDB, which is 50 seconds unless it is
configured. The server doesn't try again by itself. The hash of the new password is the slow part, and the client has to
ask again anyway when something was changed while it waited.

### Only rows that are still there

A rotation replaces what is encrypted, in rows that the account still owns. It doesn't save whole rows. A save of a row is an
upsert almost everywhere else, and would bring back what has been deleted since it was read: a Send whose file is gone, or a
membership that an administrator has ended. So everything that it writes is an `UPDATE` by the id and the owner. If there is
no such row, nothing happens.

| Row | Found by | What is replaced |
|---|---|---|
| Folder | Id and user | The name |
| Item | Id, user, and that no organization has it | The item key, the encrypted content and the reprompt setting of the request |
| Attachment | Id and item | The key and the name of the file |
| Send | Id and user | The key |
| Emergency access | Id and grantor | The key of the grantor |
| Membership | Id and user | The recovery key and its upgrade token. A revoked membership stays revoked |
| Passkey | Id and user | The user key and the public key |
| Trusted device | Id and user | The user key and the public key |
| Any device, when the sessions end | Id and user | The refresh token and the remembered second factor |
| Account | Id, and that it has the private key of before | All of it |

Folders, items, Sends, grants, passkeys and devices get a new date with it. The signature key pair is the exception. An
upgrade to version 2 creates it, so it's saved with an upsert. There is one for each account, only the account itself writes
it, and it can't be deleted without the account.

What happens when something is deleted follows from two rules:

- **The client has to send everything that is stored, and may send more.** What is stored is read inside the transaction. A
  row that the request doesn't have refuses the rotation with 400, as it would stay under the old key. A row that only the
  request has is ignored. The [validators of the official server][validators] do the same.
- **Nobody may have revised the account since the request authenticated.** Otherwise the answer is 409, whatever the revision
  was.

| Deleted | Rotation | Deletion |
|---|---|---|
| Before the rotation is sent, after the client has read it | 200 | 200 |
| While the rotation is under way, stored before it has the locks | 409, the client syncs and tries again | 200 |
| The same, but it has to wait for the rotation | 200 | 409 for a session of the account, which still has the old key. 200 for somebody else, such as the emergency contact |
| A passkey, at any time, as that doesn't revise the account | 200 | 200 |

In no case is the row back afterwards. In the second case the rotation could ignore the row as well, and the validators of
the official server would. It doesn't look at what the revision was, because the strict rule is also the one that keeps an
edit from being lost.

An administrator who ends a membership first has revised the account as well, and the rotation is refused.

[validators]: https://github.com/bitwarden/server/tree/9030c42bf7d8f9ac2ff9fee85c39588d5eb81499/src/Api/KeyManagement/Validators

### A lost answer

When the connection to the database is lost during `COMMIT`, the server can't know whether it was done. It answers 503 and
tells the other sessions nothing. The same goes for a client that doesn't get the answer. It can send the same request
again:

- Nothing was stored: the rotation runs.
- It was stored: the answer is 200, nothing is written, and the logout is announced to the other sessions, **each time** that
  the request is repeated.
- It was stored and came with a new password: the session has ended, so the answer is 401. The client logs in with the new
  password and gets the new key.

A request is a repeated one if the wrapped user key and the encrypted private key in it are the stored ones, byte by byte.
Encryption is randomized, so no other rotation has them. All other keys of the account then have to be the stored ones as
well: the public key, the signed public key, the security state and its version, the signature key pair with its algorithm,
the key id if the request has one, and the upgrade token if the account has one. If one differs the answer is 409.

The folders, items, Sends and the copies of the key for others in a repeated request aren't compared. What is in them is
ignored. A client that repeats a request sends the same bytes, and the server could only compare those with what is stored
now. Another session may have changed an item with the new key since, and then the client would be refused although its
rotation is stored. A digest of the request would tell them apart, but needs a column and a migration on each database.

### Password, address and security stamp

`post_password`, `post_email` and `post_sstamp` replaced the refresh tokens first and saved the account after. Both writes
are now one transaction that locks the account first. The logout follows the commit, and there is none when it fails, as
[BUS-04](BUS-04-forward-committed-events.md#producers) has it. DB-01 proposed this for DB-05 and DB-04 assigned it. The KDF
change was one write already.

## Evidence

[`rotation.test.mjs`](../../tools/standalone-baseline/rotation.test.mjs) runs the real server on each database.
[`vault-client.mjs`](../../tools/standalone-baseline/vault-client.mjs) is a client that encrypts for real. Its accounts have
folders, items with and without their own key, one of them in the trash, attachments, Sends, a trusted device, a passkey
with PRF keys, an emergency contact and an organization with account recovery. Its `snapshot()` logs in from scratch,
unwraps the user key with the password, and decrypts all of that. It also unwraps the user key as the device, the passkey,
the contact and the organization would, and compares them. Any item under another key makes it throw.

It uses AES-256-CBC with HMAC-SHA256 and RSA-OAEP as Bitwarden clients do. Node.js has no XChaCha20, so what a version 2 key
wraps is encrypted the same way in the envelope of version 2. The server looks at no more than the type of the envelope.

| Criterion | Evidence |
|---|---|
| Revalidate the account version and guard concurrent edits inside the transaction | *it is refused when it does not match what is stored*: eight requests that don't match, seven of them because something changed between the client's sync and its rotation. *both write at the same time*: 26 kinds of writes by another session, each sent before and after the rotation while both wait for the account. A device and a passkey get another key pair there. On the database servers the other session is on a second server process. One wins, the other gets 409, and everything opens with the key that the password gives. An approval that comes first succeeds together with the rotation, and one that comes after is refused, without the key being stored or anybody being told |
| What is deleted stays deleted | *both write at the same time* has the deletion of an item, an attachment, a folder, a Send, an emergency contact and a passkey, before and after the rotation (all databases). *another session has stored something and not committed it* (PostgreSQL) stops each of these deletions before its commit, and then the rotation with its locks, or for the passkey after it has read it and before it writes. *what was deleted since the client has read it stays deleted* (all databases): the rotation is prepared, the row is deleted, and the rotation succeeds. Each looks for the row in the database afterwards. `rotation_only_updates_rows_that_are_still_owned` is a unit test of each `UPDATE` without any lock: the row is deleted or has another owner. *the rotation locks in the order of everybody* also finds no `INSERT` among the statements of a rotation, other than that of the signature key pair |
| A membership that ends meanwhile | *the membership ends meanwhile* (all databases): it is revoked or removed before or after the rotation, which wait for the same account. The status is the one that the administrator left, or there is no row, also after the next rotation |
| Wait for too long | *it is given up when it has to wait for too long* (all databases): somebody else holds the account, or a membership on PostgreSQL. The answer is the 503, the snapshot is the one from before, the other session hears nothing and keeps working, and the same request succeeds afterwards |
| Nobody waits for each other in a circle | *the rotation locks in the order of everybody* (PostgreSQL): the locking statements that the proxy sees, their order and strength, that nothing is written before them, and that the account isn't saved with an upsert. *another session has stored something and not committed it* (PostgreSQL): an administrator who changes the membership, an emergency contact who leaves, and sessions that delete something, correct the size of an attachment, add an item, share one, or change a personal item and one of the organization together. Each is held before it goes on, until the rotation is done or waits, and then the rotation is held with its locks while they wait. None gets a 503, and everything opens. *two members change the same items* (all databases): the account and another member change two items of the organization, both favorites of both, in opposite order, while the account rotates |
| Interrupt the rotation at every write | *each step*: the connection is cut at every statement from `BEGIN` to `COMMIT` (PostgreSQL, MySQL, MariaDB), the database refuses every statement (PostgreSQL), or every row write (SQLite, MySQL, MariaDB). After each the answer is 503, the snapshot is the one from before, and the same request succeeds once it isn't interrupted |
| Lose a commit response | *the answer to the commit is lost*: the database commits, and the connection is cut before its answer arrives. The snapshot has everything under the new key. *the client sends the same request again* covers the answer of the server, also on SQLite |
| A test client can open all affected items with the matching old or new key | The snapshot, after each of the above |
| No premature logout or push | At each step the other session's socket is silent, its access token and refresh token work, and the push relay got nothing. After the commit the logout arrives at both |

Each of these runs for three rotations: with a new password, the upgrade of an account to version 2, and of an account that
is at version 2.

| Steps interrupted | New password | Upgrade | Version 2 |
|---|---:|---:|---:|
| SQLite, row writes refused | 18 | 15 | 20 |
| PostgreSQL, connection cut / statement refused | 37 / 37 | 34 / 34 | 40 / 40 |
| MySQL and MariaDB, connection cut / row writes refused | 33 / 18 | 30 / 15 | 36 / 20 |

The writes of SQLite and MySQL are counted by triggers, where the upsert of the signature key pair can count twice.

Commands, with the results of the last run, after the merge of DB-06, JOB-04 and the managed admin mode of CFG-05:

| Command | Result |
|---|---|
| `tools/standalone-baseline/run.sh sqlite` | 215 passed, 81 skipped |
| `tools/standalone-baseline/run.sh postgresql`, with `VW_BASELINE_TEST_BIN` | 502 passed, 27 skipped |
| `tools/standalone-baseline/run.sh mariadb` and `mysql`, the tests of rotations, password changes, BUS-04, DB-04 and DB-06 | passed on both |
| The same with `VW_BASELINE_INNODB_STATEMENT=1` and `--test-name-pattern="statement-based binary logging\|unplanned revision"` | passed on both |
| `cargo test` with `sqlite`, `mysql`, `postgresql`, all three, and all features of `build.yml` | passed |
| `cargo rustc -- -D warnings` with each of these | no warnings |
| `cargo clippy --workspace --all-targets` with all features of `build.yml`, `cargo fmt --all -- --check` | clean |
| `node --test tools/standalone-baseline/checks/*.test.mjs` | 19 passed |

CI runs the whole baselines of MariaDB and MySQL.

Who is first isn't always up to the test. A writer that waits for SQLite asks again after a while. On PostgreSQL a session
that has added an item, a folder or a Send shares a lock on the account already, and gets no place in the queue of those who
want to change it. The test sends those again, up to eight times, until the order is the one that it is about, and reports
it if that doesn't happen. Whoever is first, the checks of the outcome apply.

The databases ran in Apple `container` on macOS. The skipped tests need another database, Linux or an opt-in.

The push relay needs a server that trusts a certificate for the length of a test, which works on Linux. On macOS the
suite reports that it ran without push. The interrupted rotations were also run there on each database with a build that
accepts a relay over HTTP. CI runs them as they are, with push, and passed on each database. Mutant 30 only changes what is
pushed, so a run on macOS without that build doesn't notice it. With it, and in CI, *each step* fails because the relay got
a logout for a rotation that wasn't stored.

`consistency.test.mjs` has its three lines for this package at `TARGET`: *rotation, interrupted*, *rotation, item added
meanwhile* and *password change, interrupted*.

### Mutants

53 changes of the production code, each tested by itself. 52 are killed. Number 45 changes
nothing that a client can see: `DbConn::transaction` has locked the account on MySQL before the rotation does.

| # | Mutant | Killed by |
|---:|---|---|
| 1 | The logout is sent before the transaction | each step |
| 2 | An error when saving an item is ignored | each step |
| 3 | An error when saving the trusted device is ignored | each step |
| 4 | Attachments aren't saved | every snapshot after a rotation |
| 5 | The revision of the account isn't compared | both write at the same time |
| 6 | A repeated request isn't recognized | the client sends the same request again |
| 7 | A repeated request is recognized by the private key alone | the private key is as it was |
| 8 | An unchanged private key is accepted | the private key is as it was |
| 9 | Missing attachments are accepted | an attachment is added, and a unit test |
| 10 | An item that was saved since is accepted | an item is changed |
| 11 | The revision of an item is compared to the second | another rotation is done, and a unit test |
| 12 | Requests don't remember their account | both write at the same time |
| 13 | A revision doesn't compare the key, MySQL and SQLite | both write at the same time, and a unit test |
| 14 | A revision doesn't compare the key, PostgreSQL | both write at the same time |
| 15 | Trusting a device or a passkey doesn't compare the key | changes the keys of the passkey, and a unit test |
| 16 | The account is saved over any key, SQLite | changes the profile, and a unit test |
| 17 | The account is saved over any key, PostgreSQL | changes the profile |
| 18 | The account isn't locked, PostgreSQL | both write at the same time |
| 19 | The rotation locks the account `FOR UPDATE` | the rotation locks in the order of everybody, another session has stored something: deadlocks |
| 20 | Only the account is locked before the writes | the rotation locks in the order of everybody, both write at the same time: deadlocks |
| 21 | The recovery key is saved with the membership | `stale_rows_keep_the_rotated_keys` |
| 22 | The key of the contact is saved with the grant | `stale_rows_keep_the_rotated_keys` |
| 23 | The keys of a trusted device are saved with the device | `stale_rows_keep_the_rotated_keys` |
| 24 | A permanent failure of the database is left as it is, which is a 400 | the database refuses what it writes for good |
| 25 | A password change isn't a transaction | password change, in consistency.test.mjs |
| 26 | A password change locks the devices first | changes the password: deadlocks |
| 27 | The signature key pair isn't saved | each step |
| 28 | The upgrade token isn't stored on the membership | each step |
| 29 | The account is saved over any key, MySQL | changes the profile |
| 30 | Only the push of the logout is sent before the transaction | each step, and the answer to the commit is lost |
| 31 | A copy of the key is replaced without revising the account | trusts its device again, changes the key pair of the passkey |
| 32 | The rotation keeps the key pair of a device that it read before the lock | trusts its device again |
| 33 | The same for a passkey | changes the key pair of the passkey |
| 34 | An approval is stored whatever the key | approves the login of another device |
| 35 | An approval revises the account | approves the login of another device |
| 36 | An approval is announced before it is stored | approves the login of another device |
| 37 | Ending the trust of devices doesn't lock the account | no longer trusts the device |
| 38 | The event about the password is logged before the change is stored | password change, in bus-04.test.mjs |
| 39 | The other account keys of a repeated request aren't compared | the client sends the same request again |
| 40 | Its signature keys aren't compared | the client sends the same request again |
| 41 | Its upgrade token isn't compared | the client sends the same request again |
| 42 | The memberships are locked last | the rotation locks in the order of everybody |
| 43 | The attachments aren't locked before the account | the rotation locks in the order of everybody |
| 44 | The rotation saves the account with the upsert | another session has stored something: deadlocks |
| 45 | The account isn't locked a second time, MySQL | survives, see above |
| 46 | Saving a recovery key doesn't lock the organization first | the rotation locks in the order of everybody |
| 47 | The rotation saves the whole folder with an upsert | `rotation_only_updates_rows_that_are_still_owned` |
| 48 | The same for a Send | `rotation_only_updates_rows_that_are_still_owned` |
| 49 | The same for an item | `rotation_only_updates_rows_that_are_still_owned` |
| 50 | The same for an attachment | `rotation_only_updates_rows_that_are_still_owned` |
| 51 | The key of a Send is replaced whoever owns it | `rotation_only_updates_rows_that_are_still_owned` |
| 52 | The content of an item is replaced although an organization has it | `rotation_only_updates_rows_that_are_still_owned` |
| 53 | New refresh tokens are saved with the whole device | the rotation locks in the order of everybody |

The second and third survived at first. The trigger that refuses a write lost its count when the statement was undone, so
every later write failed too and hid the ignored error. It keeps its count now.

## Differences from before

Standalone servers answer as before, other than in these cases:

- **409 is an ordinary failure for the clients.** `api.service.ts` and `cipher.service.ts` of the
  [pinned web client](NET-01-client-proxy-requirements.md) have no case for it: no sync and no second try. The user has to
  sync and repeat what they did. How browser, desktop and mobile clients show it, and whether a form keeps its content, is
  unverified. For the table of
  [REL-00](REL-00-standalone-compatibility.md#intentional-fixes-and-documented-side-effects).
- **A write that was overtaken by a rotation is refused with 409**, and a rotation that was overtaken by a write as well.
  Before, both succeeded, and one of them left something that can't be decrypted or was lost. That also goes for a change of
  the profile that was sent during a rotation.
- **A rotation waits for other writers, and they wait for it.** On SQLite that is every writer of the server for as long
  as the rotation takes to write.
- **A rotation without all attachments is refused** if their keys are under the user key. They kept the
  old key, and couldn't be opened afterwards. Current clients send them.
- **`lastKnownRevisionDate` counts to the millisecond in a rotation.** An edit allows a second. A rotation replaces every
  item at once, and there is no later sync that would bring a lost edit back.
- **A rotation leaves the folder, the favorite and the archive date of an item alone.** It only replaces what is encrypted,
  like upstream. Before, it also saved those from the request.
- **The private key has to be encrypted again.** A request with the stored one was accepted, and the account lost its
  private key.
- **Repeating a stored rotation answers 200**, writes nothing and announces the logout again. With other keys of the account
  in it the answer is 409.
- **Trusting a device, ending that trust, adding a passkey and replacing its keys revise the account.** Clients that compare
  the revision date sync once more.
- **Ending the trust of several devices is all or nothing.** An unreadable device is an error, and was skipped before.
- **The event about a changed password is logged after the change is stored.** It was logged before, also when the change
  then failed. Changes of the address, the stamp and the KDF, and rotations, log no event.
- **An outage during a rotation, or a change of the password, the address or the stamp, is a 503** with the body of
  [IAM-04](IAM-04-outages-and-rejection.md). It was a 400. Other errors of the database are a 500.
- **A change of the password, the address or the stamp that fails keeps the sessions.** Their refresh tokens were replaced
  before.
- On MySQL and MariaDB a new account with an address that another one has is an error, as on the other databases. Saving an
  account was an upsert there that matched any unique key. It is an update or an insert now, as an upsert can't have a
  condition.
- On PostgreSQL, reserving a file Send makes 9 round trips instead of 8, and reserving an attachment 15 instead of 14. Both
  used one statement for the data and the revision, which doesn't compare the keys. They are separate statements of the
  same transaction now, as for the other writes. Saving a text Send changes in the same way.

A failure of the database that isn't temporary is a 500, as the failure contract has it: trying again won't help. A trigger
that refuses a row shows the difference. PostgreSQL gives its error the SQLSTATE P0001, which is none of an outage, so the
answer is 500. Diesel passes on no code from SQLite, so IAM-04 takes every unknown error of SQLite for a temporary one and
answers 503. That is on the safe side for clients, which keep their session and what they have cached.

`DbConn::transaction` turns a transient failure into that 503 since DB-06, and leaves the status of every other error as it
is. For those the rotation still calls `Error::auth_storage`, as a permanent failure of the database would be a 400
otherwise. A refusal keeps its 409 or 400 through both.

## Known limits

- **Access tokens from before `rotate-user-keys` stay valid until they expire**, two hours by default, as upstream. A client
  that missed the logout can use one to add an item under the old key *after* the rotation. It is refused if the client
  sends `encryptedByKeyId` and the account has a key id. With a new password the old tokens end with the rotation. For
  **IAM-05**.
- **Organization recovery and emergency takeover** still change the account in several steps, hazard 9 of DB-01. They keep
  the user key. They belong to a follow-up package, see [below](#for-other-packages).
- **The push of a logout is an attempt.** After the commit the server asks the database whether the user has a device to
  push to. If that fails it pushes nothing, as before, and the rotation still answers 200. The sockets don't depend on it.
- **Folders have no revision in the request.** A folder that was renamed after the client's sync and before the request gets
  the name that the client had.
- **A rotation holds all rows of the user until it commits.** Another writer waits for one of them as long as a rotation
  would, and then gets a 503. On PostgreSQL these include the memberships, so the administration of an organization waits
  for the rotations of its members. The other way around, a rotation waits for an administrative change, and a large one can
  take [more than 5 seconds](DB-06-compound-mutations.md#behaviour-under-overload-and-long-administrative-changes). Then the
  client has to send the rotation again.
- **The comparison of the account is strict.** Any revision between authentication and the lock refuses the rotation, such as
  a change in an organization of the user. Nothing is written and the client can repeat it.
- **A login request that is approved before a rotation commits** keeps the user key that it was approved with. The rotation
  doesn't wait for it to be collected, and doesn't remove it. The device that asked gets the previous key if it collects the
  answer afterwards. It can do so until the job that purges these requests finds this one older than 15 minutes. An
  approval that is stored after the rotation is refused.
- **Another key pair for a device or passkey, stored after the client has read the old one and before its rotation
  authenticates,** isn't noticed. The request doesn't say which public key the copies in it are for, or when they were read.
  The copy can't be opened then, and the device has to be trusted again. Items have `lastKnownRevisionDate` for this.
- **An account without a private key** has no mark by which the writes of others notice a rotation. It can't rotate either.

## For other packages

- **Later writes of personal data** A write that is encrypted with the user key is covered when it revises the account in a
  `DbConn::transaction`, and needs no check of its own. Use the methods above to save a copy of the user key. The [order of
  the locks](#order-of-the-locks) holds for its transactions as well.
- **Saving a membership** `Membership::save` leaves the recovery key and the upgrade token of a row that exists alone. Who
  changes those, as accepting and enrolling do, needs `save_recovery_key` in the same transaction. An insert has all
  columns.
- **BUS-05** When a request has an account, the `UPDATE` in `User::write_revisions` that revises it on PostgreSQL returns
  `(uuid, updated_at, is_replaced)` for each account. A capture of revisions can take the first two from there, after the
  check of the third, and needs the previous revision from the locking `SELECT` before it, which only runs for several
  accounts at once. `User::save_rotated` and `User::save` return the revision that they stored.
- **BUS-04** The logout of a rotation is sent after the commit, and again when the client repeats a rotation that it
  doesn't know the end of. If the process ends right after the commit, nobody is told. The refresh tokens are replaced in
  the transaction, so the sessions notice at their next refresh.
- **IAM-05** A device row that is saved as a whole from a copy that was read before the sessions ended can restore session
  state that was revoked, as [IAM-03](IAM-03-authentication-state-store.md#hand-offs) has it. Ending the sessions in one
  transaction doesn't change that. The access tokens above, and the check of the full state after a registration or login
  with an ambiguous answer, which [FND-04](FND-04-fault-environment.md) had for DB-05, are its as well. A rotation has
  neither a registration nor a login.
- **Follow-up: organization recovery and emergency takeover, atomic with ending the sessions.** The rest of hazard 9, and
  what [IAM-04](IAM-04-outages-and-rejection.md#hand-offs) left for a takeover whose memberships can't be read or removed.
