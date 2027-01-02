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
2. Begin a transaction (`DbConn::transaction_with_revision` of DB-04) and lock the account.
3. Stop here with success if this exact rotation is stored already, see [a lost answer](#a-lost-answer).
4. Refuse if the account was revised since the request authenticated. Each write of a personal item revises it, so that
   covers the security stamp, the keys and the set of items.
5. Read everything that is under the user key, and check the request against that.
6. Write the folders, emergency contacts, recovery keys, passkeys, Sends, items with their attachments, trusted devices,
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
- **`User::with_current_key`**, for what holds a copy of the user key without revising the account: trusting a device,
  adding a passkey and changing the keys of one.

All three answer 409, and their transaction is rolled back.

The copies of the user key that are in the rows of emergency contacts, memberships and devices are no longer part of
saving such a row. A change of the membership by an administrator that was read
before the rotation would otherwise write the old ones back. They have methods of their own: `save_with_key`, `save_with_recovery_key`, `save_trust`.

### Order of the locks

On PostgreSQL an edit locks its item first and the account last, when it revises it. A rotation does the same: it first
locks the rows of the user that it is going to write, and then the account. Devices come after the account. The lock of the
account is `FOR UPDATE`. With the weaker `FOR NO KEY UPDATE` the tests ran into deadlocks: a request that adds an item holds
a share lock on the account because of the foreign key, and the save of the account at the end of the rotation has to wait
for that, while the other request waits to revise the account. On MySQL and MariaDB every transaction locks the accounts
first, as in DB-04. SQLite has one writer.

### A lost answer

When the connection to the database is lost during `COMMIT`, the server can't know whether it was done. It answers 503 and
tells the other sessions nothing. The same goes for a client that doesn't get the answer. It can send the same request
again:

- Nothing was stored: the rotation runs.
- It was stored: the private key and the wrapped user key in the request are the stored ones. Encryption is randomized, so
  no other rotation has them. The answer is 200, nothing is written, and the other sessions are told now.
- It was stored and came with a new password: the session has ended, so the answer is 401. The client logs in with the new
  password and gets the new key.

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
| Revalidate the account version and guard concurrent edits inside the transaction | *it is refused when it does not match what is stored*: eight requests that don't match, seven of them because something changed between the client's sync and its rotation. *both write at the same time*: 18 kinds of writes by another session, each sent before and after the rotation while both wait for the account. On the database servers the other session is on a second server process. One wins, the other gets 409, and everything opens with the key that the password gives |
| Interrupt the rotation at every write | *each step*: the connection is cut at every statement from `BEGIN` to `COMMIT` (PostgreSQL, MySQL, MariaDB), the database refuses every statement (PostgreSQL), or every row write (SQLite, MySQL, MariaDB). After each the answer is 503, the snapshot is the one from before, and the same request succeeds once it isn't interrupted |
| Lose a commit response | *the answer to the commit is lost*: the database commits, and the connection is cut before its answer arrives. The snapshot has everything under the new key. *the client sends the same request again* covers the answer of the server, also on SQLite |
| A test client can open all affected items with the matching old or new key | The snapshot, after each of the above |
| No premature logout or push | At each step the other session's socket is silent, its access token and refresh token work, and the push relay got nothing. After the commit the logout arrives at both |

Each of these runs for three rotations: with a new password, the upgrade of an account to version 2, and of an account that
is at version 2.

| Steps interrupted | New password | Upgrade | Version 2 |
|---|---:|---:|---:|
| SQLite, row writes refused | 33 | 26 | 35 |
| PostgreSQL, connection cut / statement refused | 37 / 37 | 34 / 34 | 40 / 40 |
| MySQL and MariaDB, connection cut / row writes refused | 35 / 32 | 32 / 25 | 38 / 34 |

The writes of SQLite and MySQL are counted by triggers, where an upsert counts for its insert and its update.

Commands, with the results of the last run:

| Command | Result |
|---|---|
| `tools/standalone-baseline/run.sh sqlite` | 159 passed, 32 skipped |
| `tools/standalone-baseline/run.sh postgresql`, with `VW_BASELINE_TEST_BIN` | 302 passed, 24 skipped |
| `tools/standalone-baseline/run.sh mariadb`, with `VW_BASELINE_TEST_BIN` | 168 passed, 26 skipped |
| `tools/standalone-baseline/run.sh mysql`, with `VW_BASELINE_TEST_BIN` | 168 passed, 26 skipped |
| The same for MariaDB and MySQL with `--test-name-pattern="statement-based binary logging\|unplanned revision"` | passed |
| `cargo test` with each feature set of `build.yml` | passed |
| `cargo clippy --workspace --all-targets` with the features of `build.yml`, `cargo fmt --all -- --check` | clean |
| `node --test tools/standalone-baseline/checks/*.test.mjs` | 18 passed |

On MySQL the three tests that refuse a row write first failed because of their own trigger, and passed in a run of their own
after that was corrected. The count is of both runs. The databases ran in Apple `container` on macOS. The skipped tests need
another database, Linux or an opt-in.

The push relay needs a server that trusts a certificate for the length of a test, which works on Linux. On macOS the
suite reports that it ran without push. The interrupted rotations were also run there on each database with a build that
accepts a relay over HTTP, and CI runs them as they are.

`consistency.test.mjs` has its three lines for this package at `TARGET`: *rotation, interrupted*, *rotation, item added
meanwhile* and *password change, interrupted*.

### Mutants

30 changes of the production code, each built and tested by itself. All are killed.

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
| 18 | The account isn't locked | both write at the same time |
| 19 | The account has the weaker lock | adds an item, a folder or a Send: deadlocks |
| 20 | The account is locked before the items | both write at the same time: deadlocks |
| 21 | The recovery key is saved with the membership | `stale_rows_keep_the_rotated_keys` |
| 22 | The key of the contact is saved with the grant | `stale_rows_keep_the_rotated_keys` |
| 23 | The keys of a trusted device are saved with the device | `stale_rows_keep_the_rotated_keys` |
| 24 | A storage failure isn't reported as 503 | each step |
| 25 | A password change isn't a transaction | password change, in consistency.test.mjs |
| 26 | A password change locks the devices first | changes the password: deadlocks |
| 27 | The signature key pair isn't saved | each step |
| 28 | The upgrade token isn't stored on the membership | each step |
| 29 | The account is saved over any key, MySQL | changes the profile |
| 30 | Only the push of the logout is sent before the transaction | each step, and the answer to the commit is lost |

The second and third survived at first. The trigger that refuses a write lost its count when the statement was undone, so
every later write failed too and hid the ignored error. It keeps its count now.

## Differences from before

Standalone servers answer as before, other than in these cases:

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
- **Repeating a stored rotation answers 200** and writes nothing.
- **An outage during a rotation, or a change of the password, the address or the stamp, is a 503** with the body of
  [IAM-04](IAM-04-outages-and-rejection.md). It was a 400. Other errors of the database are a 500.
- **A change of the password, the address or the stamp that fails keeps the sessions.** Their refresh tokens were replaced
  before.
- On MySQL and MariaDB a new account with an address that another one has is an error, as on the other databases. Saving an
  account was an upsert there that matched any unique key. It is an update or an insert now, as an upsert can't have a
  condition.
- On PostgreSQL, reserving a file Send makes 9 round trips instead of 6, and reserving an attachment 15 instead of 12. Both
  used one statement for the data and the revision. That can't be refused after it has compared the keys, as it would have
  stored the data already, so they are transactions like the other writes. Saving a text Send changes in the same way.

A transient failure keeps the classification of `Error::auth_storage`, which the rotation calls on the result of its
transaction. DB-06 is changing where that happens for all transactions. Nothing here depends on the place.

## Known limits

- **Access tokens from before `rotate-user-keys` stay valid until they expire**, two hours by default, as upstream. A client
  that missed the logout can use one to add an item under the old key *after* the rotation. It is refused if the client
  sends `encryptedByKeyId` and the account has a key id. With a new password the old tokens end with the rotation.
- **Organization recovery and emergency takeover** still change the account in several steps, hazard 9 of DB-01. They don't
  rotate the user key. DB-01 has DB-05 as their owner *to confirm*, and that is still open.
- **The push of a logout is an attempt.** After the commit the server asks the database whether the user has a device to
  push to. If that fails it pushes nothing, as before, and the rotation still answers 200. The sockets don't depend on it.
- **Folders have no revision in the request.** A folder that was renamed after the client's sync and before the request gets
  the name that the client had.
- **The comparison of the account is strict.** Any revision between authentication and the lock refuses the rotation, such as
  a change in an organization of the user. Nothing is written and the client can repeat it.
- **Approved login requests of other devices** contain the user key from when they were approved. One that is approved before
  a rotation and collected after gives the device the old key. It expires within minutes.
- **Registration and login with an ambiguous answer** are as they were. [FND-04](FND-04-fault-environment.md) names DB-05 for
  a check of their full state in the two-replica drills. A rotation has neither, so that check isn't part of this.
- **An account without a private key** has no mark by which the writes of others notice a rotation. It can't rotate either.

## For other packages

- **DB-06** A write that is encrypted with the user key is covered when it revises the account in a `DbConn::transaction`, and
  needs no check of its own. Use the methods above to save a copy of the user key. Lock items before the account on
  PostgreSQL, and the account before its devices.
- **BUS-04** The logout of a rotation is sent after the commit, and again when the client repeats a rotation that it
  doesn't know the end of. If the process ends right after the commit, nobody is told. The refresh tokens are replaced in
  the transaction, so the sessions notice at their next refresh.
