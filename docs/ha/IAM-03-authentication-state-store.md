# IAM-03 Authentication state store

What an authentication keeps between its steps is now behind one interface, `AuthenticationStateStore`. The only store is
the SQL one, on the tables that were there before. Work package IAM-03 of the
[HA campaign](https://github.com/andrewreid/vaultwarden/wiki/HA-Identity-and-Sessions#iam-03-extract-authenticationstatestore-with-sql-first), after [IAM-01](IAM-01-authentication-state.md)
and [IAM-02](IAM-02-identity-proof.md), with the errors of [IAM-04](IAM-04-outages-and-rejection.md), and under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

It comes in two parts, as separate commits:

1. **The extraction changes nothing.** The store calls the model functions that the handlers called before, so statements,
   order, answers and log lines are the same. See [the comparison](#old-and-new).
2. **Consumption is atomic.** This changes single statements, and what a server does when the same state is used twice at
   the same time. See [what changes](#atomic-consumption). It closes finding 5 of IAM-01.

There is no new setting, table, migration, dependency or output.

## Parts

| Part | What it is |
|---|---|
| [`src/auth/state.rs`](../../src/auth/state.rs) | The trait, `ChallengeKind`, and `SqlAuthenticationStateStore`, which borrows the connection of the request |
| [`src/auth/state/tests.rs`](../../src/auth/state/tests.rs) | The contract, generic over the trait, the checks of the factors that use it, and the races |
| `state::store(conn)` | How a handler gets the store. Consumers are concrete, as FND-05 asks |
| Models in `src/db/models` | The statements. The conditional ones are next to those that were there |

`capabilities()` returns `&[]`. What the SQL store guarantees is as durable and shared as its database.

## Each item

**In the store:**

| State | Where | Lives for | Used up by |
|---|---|---|---|
| SSO authorization: state, nonce, PKCE challenge, hash of the browser's cookie, then the provider's answer and the identity | `sso_auth` | 10 minutes, checked by the lookup | `consume_sso`, a conditional delete, after the second factor. The PKCE *verifier* stays with the client and is never stored |
| WebAuthn challenge for the second factor | `twofactor` type 1004 | Until it is replaced. One per account | `consume_challenge`, before the answer is checked. A wrong answer uses it up, as before |
| WebAuthn challenge to register a security key | `twofactor` type 1003 | The same | `consume_challenge`, as above |
| Code of the email second factor | `twofactor` type 1, in one value with the address, which is durable | 600 s, `EMAIL_EXPIRATION_TIME`, and 3 attempts | `update_challenge`: the row stays and the code goes |
| Code for a protected action | `twofactor` type 2000 | The same. After the last attempt the row stays, to count | `consume_challenge` |
| Duo context: state, nonce, user | `twofactor_duo_ctx` | 300 s | `consume_duo_context`, before the exchange with Duo |
| Login request that another device approves | `auth_requests` | 5 minutes for a login, 15 until the purge | Answered once by `approve_auth_request` or `deny_auth_request`. Used for one login by `consume_auth_request`, which was atomic |
| Marker of a pending second factor | `twofactor_incomplete` | Until the login completes or the job warns | `mark_second_factor_complete`. It proves nothing but that a first step passed, and can be repeated |
| Last time step of TOTP | `twofactor.last_used` | As long as the factor | `accept_totp_step`. **Global replay state**, see below |
| Last challenge that a passkey answered | `webauthn_credentials.last_challenge_issued_at` | As long as the passkey | `consume_passkey_challenge`, which was atomic. **Global replay state**, see below |

**Left where it is, on purpose.** All of this is authoritative. It is read from its own row each time, and nothing caches it.

| State | Why |
|---|---|
| Remember tokens (`devices.twofactor_remember`), devices, refresh tokens, trust keys | Durable trust in a device. IAM-05 |
| Security stamp, recovery code, TOTP secrets, security keys with their counters, passkeys | Credentials and revocation |
| Code to enrol an email address (`twofactor` type 1002) | Needs a login, and the row *becomes* the factor |
| YubiKey OTP | The server keeps nothing. Yubico's counter, or that of the configured server, refuses a second use |
| Codes of Sends (`sends_otp`) | The Send grant has its own path, and deletes them conditionally |
| Code to change the email address (`users`) | Part of the account |
| Purges and the deletion of an account | Retention. They belong to their jobs (JOB-05) and to the account |

**Needs no store**, as the state travels in a signed token or stays in the browser: the challenges of a passkey login
(17 minutes) and registration (7 minutes, where the unique credential id is what keeps it single use), the `api.2fa` tokens of
the setup pages, the token that lets an SSO login ask for a code by email, and the cookie `VW_SSO_BINDING`.

### Replay state stays authoritative

`accept_totp_step` and `consume_passkey_challenge` write the same columns as before. They are in the trait because recording
and refusing are one operation. **A store for short-lived state must not take them over** in memory or with an expiry: a lost
step makes a used code valid again. If such a store is ever added, these two go to SQL regardless.

## On another replica

Every step finds its state in SQL. **No flow needs state of the replica that started it**, so nothing here needed a schema
change or a decision. What replicas have to share is the database, the RSA key, `DOMAIN` and the configuration.

What is in the memory of one replica, and why a login does not depend on it:

| State | Effect on a login that continues elsewhere |
|---|---|
| `LIMITER_LOGIN`, `LIMITER_UNAUTHENTICATED`, `LIMITER_ADMIN` | A budget per replica. IAM-05 or NET |
| `WS_ANONYMOUS_SUBSCRIPTIONS`, `WS_USERS` | An approval only reaches a connection on its own replica. The device that waits also polls, and that completes the login. BUS |
| `CLIENT_CACHE` | Each replica does the provider's discovery itself. A configuration cache |
| `REFRESH_CACHE` | Not part of a login. IAM-05 |
| `WEBAUTHN`, the token for the push relay | Configuration, and a credential that can be requested again |

[`auth-state.mjs`](../../tools/fault-environment/auth-state.mjs) runs two replicas on PostgreSQL. Each flow starts on A and
finishes on B, and what was used is refused on both: SSO with and without a second factor, passkey, code by email, approval,
security key with its registration, TOTP, and a code for a protected action. It also uses a remember token on the other
replica, and one that was replaced, which is refused.

```sh
tools/fault-environment/run.sh auth-state
```

## Atomic consumption

Before, most of this state was found with one statement and used up with another that didn't check whether it was still
there. **Two requests at the same time could both pass with the same code or challenge**, on one server as well as on two.
They had to hold what one of them needed anyway, so this weakens single use, not the secrets themselves. The scenario shows it
on a build of `main`: both replicas accept the same TOTP code, code by email, code for a protected action, answer to a login
request, and SSO authorization with an identity. With a security key both got past the challenge. Duo and the provider of SSO exchange their own code once, which limits those two.

Now each of these is **one conditional write, and only who changed the row goes on**:

| Operation | Condition |
|---|---|
| Redeem an SSO authorization | It is still there |
| Record the answer of the provider | The authorization is there and has no identity yet. It is not created again |
| Record the identity | The same, and it has the code that was exchanged |
| Use up a challenge or a code for a protected action | The row is there with the data that was checked |
| Count an attempt, or use up a code by email | The data is that which was checked |
| Accept a TOTP step | It is later than the last one |
| Use a Duo context | It is still there |
| Approve or deny a login request | It wasn't answered |

One table row and one statement, so this holds at the default isolation of all four databases, and needs no transaction.

**What a client can notice:**

- Of several requests at the same time with the same code, one passes. The others get the answer, log line and event that
  they would have got a moment later.
- **A right code by email or for a protected action is refused if another attempt was counted since it was read.** The next
  try works. This is so that guesses in parallel gain nothing: each attempt is checked against a count that is current.
- A wrong guess at the same time as another isn't counted twice. It can't pass either, for the same reason.
- If the Duo context can't be deleted, the login fails with that error. Before, the error was ignored and the context stayed.

MySQL and MariaDB compare `data` by the collation of the column, which ignores case. The values differ in their digits or in
the id of the row, so this makes no difference.

### Not changed

- **One WebAuthn challenge per account** (IAM-01, finding 6): two logins at the same time still break each other, as
  `twofactor` has one row per account and type. Changing that needs another key, so a migration. An alternative without one is a signed
  token, as passkeys have, with a record of its use.
- **The provider's tokens are in plain text in `sso_auth`** (finding 13), until the login ends or the row is purged.
- The list of security keys is read, changed and written as a whole. Two first keys that are added at the same time can lose
  one. For all other changes see [DB-03](DB-03-serialized-migrations.md#security-keys).
- The recovery code is used up in several statements. By then there are no factors left for it to replace.
- Two requests for a code at the same time can both get past the wait of 30 seconds.
- Two first steps of a login from the same new device can collide when they record the pending second factor.

## Outages

The store keeps what [IAM-04](IAM-04-outages-and-rejection.md) established: **a failed statement is never an answer.** Each `find`
and each conditional write of the SQL store returns a database error as `Error::auth_storage` classifies it, so an outage
becomes the 503 of IAM-04 and not a missing challenge, a lost race or an unused TOTP step. `None` and `false` only come from a
statement that ran. A `save` or `mark` returns the error as it is, and its caller classifies it as on `main`.

Nothing is used up by a lookup that failed, so the same code works when the database is back. After a write whose outcome is
unknown it may be used up, and the client has to start again.

Two lookups on `main` still took a failure for an absent row, and are outages now as well: the challenge to register a
security key, and the last code for a protected action when another one is requested.

## Exceptions

**Files**, approved by the orchestrator. FND-05 gives IAM-03 `src/auth.rs`, `src/api/identity.rs`, `src/sso.rs` and their
submodules. The state is also used in `src/api/core/accounts.rs`, `src/api/core/webauthn_login.rs` and
`src/api/core/two_factor/` (`authenticator.rs`, `duo_oidc.rs`, `email.rs`, `protected_actions.rs`, `webauthn.rs`), which change
only where they call the store. The conditional statements are in `src/db/models` (`auth_request.rs`, `sso_auth.rs`,
`two_factor.rs`, `two_factor_duo_context.rs`), next to those that they replace.

## Old and new

- **Statements.** 42 steps of all flows except Duo ran on SQLite with the query log on. The extraction alone was compared
  with `main` before IAM-04: the 277 statements, all log lines and the answers are the same. The branch with atomic
  consumption and the errors of IAM-04 was compared with `main` after it (`ea8c9a9b`): also 277 statements in the same
  order, where each changed one replaces one other, and the same log lines and answers. For Duo, the diff shows the calls
  one to one.
- **Fixtures.** The expectations of `identity.test.mjs`, `oidc.test.mjs` and `consistency.test.mjs` didn't change.
- **Gaps of IAM-02.** That SSO asks for the second factor of the account, that the PKCE verifier is checked again with it,
  and the deadline of a Duo context are now pinned. These pass on `main` as well.

## Tests

| What | Where |
|---|---|
| The contract: each step finds the last, expiry on either side, replacement, other accounts and unknown ids, one use of two that found it, and nothing restored | `auth::state::tests`, on SQLite with `cargo test` |
| TOTP, codes by email and for protected actions: wrong codes, the limit of attempts, expiry on either side, reuse on another connection | The same |
| Eight connections at the same time, for each kind of state: exactly one wins | The same |
| Each lookup and conditional write, and each check of a factor, while the database fails: 503, nothing used up, and each code still works once after it | The same |
| All of that on PostgreSQL, MariaDB and MySQL | [`auth-state.test.mjs`](../../tools/standalone-baseline/auth-state.test.mjs), with `VW_BASELINE_TEST_BIN` |
| A failed read of each challenge, over HTTP: security key with its registration, code by email, code for a protected action | The same file, on PostgreSQL |
| Two replicas, with a lock that makes both read before either writes | [`auth-state.mjs`](../../tools/fault-environment/auth-state.mjs) |

**Not covered from end to end:** Duo, which needs its service. The store, the races and the deadline are tested, the
exchange isn't.

## Strength

Each mutation was built and run on its own. All of them fail, and without one everything passes.

| Mutation | Fails |
|---|---|
| SSO authorization: redemption succeeds on a miss | `sql_store_on_sqlite` |
| SSO authorization: not deleted | `sql_store_on_sqlite` |
| SSO authorization: expiry not checked by code | `sql_store_on_sqlite` |
| SSO authorization: expiry not checked by state | `sql_store_on_sqlite` |
| SSO authorization: answered again after it has an identity | `sql_store_on_sqlite`, and `oidc.test.mjs`, a late callback |
| SSO authorization: identity recorded for a code that was replaced | `sql_store_on_sqlite` |
| SSO authorization: identity replaced by another one | `sql_store_on_sqlite` |
| SSO authorization: a refused callback names the state, in the answer or only in the log | `oidc.test.mjs`, a late callback |
| Challenge: used although its data changed | `sql_store_on_sqlite` |
| Challenge: consumption succeeds on a miss | `sql_store_on_sqlite` |
| Code: attempt ignores what was stored since | `sql_store_on_sqlite` |
| Challenge: found for another account | `sql_store_on_sqlite` |
| TOTP: the same step is accepted again | `sql_store_on_sqlite` |
| TOTP: step not recorded | `sql_store_on_sqlite` |
| TOTP: lost race ignored by the check | `sql_store_on_sqlite` |
| Duo context: used twice | `sql_store_on_sqlite` |
| Duo context: deadline not checked | `a_context_is_extracted_once_and_before_its_deadline` |
| Approval: answered twice | `sql_store_on_sqlite` |
| Approval: denied after it was approved | `sql_store_on_sqlite` |
| Approval: used for a second login | `sql_store_on_sqlite` |
| Approval: found for another account | `sql_store_on_sqlite` |
| Passkey: the same challenge is accepted again | `sql_store_on_sqlite` |
| Email code: expiry not checked | `sql_store_on_sqlite` |
| Email code: attempts not limited | `sql_store_on_sqlite` |
| Email code: lost race ignored by the check | `sql_store_on_sqlite` |
| Protected action: expiry not checked | `sql_store_on_sqlite` |
| Protected action: attempts not limited | `sql_store_on_sqlite` |
| Protected action: lost race ignored by the check | `sql_store_on_sqlite` |
| Security key: lost race ignored by the check | `auth-state.mjs`, a security key |
| SSO login: lost race ignored at the redemption | `auth-state.mjs`, the same SSO authorization on both |
| SSO login: verifier not checked the second time | `oidc.test.mjs`, second factor |
| Approval: login ignores that it was used | `auth-state.mjs`, a login that another device approves |
| Remember token: compared to nothing | `identity.test.mjs`, remembered device |
| Challenge: failed read counts as absent | `sql_store_on_sqlite` |
| Challenge: failed consumption counts as a lost race | `sql_store_on_sqlite` |
| TOTP: failed read of the last step counts as unused | `sql_store_on_sqlite` |
| SSO authorization: failed read by code counts as absent | `sql_store_on_sqlite` |
| Pending second factor: failed read counts as not pending | `sql_store_on_sqlite` |
| Approval: failed use isn't an outage | `sql_store_on_sqlite` |

## Hand-offs

- **IAM-05**: the whole-row saves of a device can still restore a replaced remember token or refresh token. The conditional
  writes here show a way. The limiters and `REFRESH_CACHE` are its as well.
- **IAM-06**: a client that is offline needs none of this state. It matters at the reconnect: somebody who has to log in again
  after a failover starts from the first step, as the state of an unfinished login can be gone with the old database.
- **DB-07 and LAB**: one winner needs one writer. A promoted database that lost the last writes takes codes that were used
  already, within their lifetime. What TOTP and passkeys record is part of what a failover must not lose.
- **AVL-03**: **checking a factor writes**, also when the answer is wrong, and the challenge is used up before it is checked. So
  admission has to come before `twofactor_auth` and the validators, not after the proof. The same goes for
  `GET /identity/connect/oidc-signin`, a GET that writes, and for the redemption of a code, which the provider only
  exchanges once.
- **Jobs** (JOB-05): the purges stay with their jobs. None of them is needed for correctness, as every check looks at the age.
